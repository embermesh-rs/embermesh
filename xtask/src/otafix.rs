//! `otafix-pack`: repackages an OTAFIX bootloader updater (`update-*_nosd.uf2`) as a legacy DFU
//! bootloader package, the format the web flasher sends over serial DFU.
//!
//! The updater is a UF2 of family 0xD663823C that carries the MBR, the bootloader image at
//! 0xF4000 and the two UICR words that locate it. The bootloader's own UF2 path stages the
//! bootloader blocks at the top of the application area and then asks the MBR to copy them into
//! place; the legacy DFU path does the same with a `bootloader` image. This tool builds that
//! image from the blocks (everything from 0xF4000 up to the last bootloader block, gaps 0xFF)
//! and wraps it with [`dfu_pkg`], with the bootloader "unlock" device revision and the one
//! SoftDevice the board runs as `sd_req`, so the installed bootloader refuses it on a board with
//! another SoftDevice.
//!
//! The input is an untrusted file (the release job checks its sha256 against the pin first, but
//! this still validates it): every block must be well formed and inside the MBR, the bootloader
//! window or the UICR words; the UICR must name the bootloader at 0xF4000 and the MBR parameter
//! page at 0xFE000 (the same check the bootloader makes before it accepts the UF2); and the image
//! must carry the `Board-ID`, the version and the SoftDevice the caller says it has.

use std::path::Path;

use crate::dfu_pkg::{self, Kind};
use crate::table::Board;
use crate::{Error, Result};

const MAGIC0: u32 = 0x0A32_4655;
const MAGIC1: u32 = 0x9E5D_5157;
const MAGIC_END: u32 = 0x0AB1_6F30;
/// Family id of an OTAFIX (Adafruit) bootloader update.
const FAMILY_BOOTLOADER: u32 = 0xD663_823C;
/// The flag that says the family id field is set.
const FLAG_FAMILY: u32 = 0x2000;
/// UF2 block size and the room for data in it.
const BLOCK: usize = 512;
const MAX_PAYLOAD: usize = 476;
/// The MBR.
const MBR_END: u32 = 0x1000;
/// Where the bootloader lives, and the page after it (the MBR parameters).
const BL_START: u32 = 0xF_4000;
const MBR_PARAMS: u32 = 0xF_E000;
/// The UICR block that names them.
const UICR: u32 = 0x1000_1000;
const UICR_END: u32 = 0x1000_1100;
/// At most this many blocks (the whole file is about 150).
const MAX_BLOCKS: usize = 1024;

/// A SoftDevice a bootloader build can run on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SoftDevice {
    /// The name the lock and the manifest use (`S140 6.1.1`); the bootloader image spells it in
    /// lower case after its version.
    pub(crate) text: &'static str,
    /// The firmware id the DFU package requires.
    pub(crate) fwid: u16,
}

const S140_V6: SoftDevice = SoftDevice {
    text: "S140 6.1.1",
    fwid: 0x00B6,
};
const S140_V7: SoftDevice = SoftDevice {
    text: "S140 7.3.0",
    fwid: 0x0123,
};

/// The SoftDevice the EmberMesh images of `board` are built for (their application base), or
/// `None` for a board that has none.
fn board_softdevice(board: Board) -> Option<SoftDevice> {
    match board.sd_fwid()? {
        0x00B6 => Some(S140_V6),
        0x0123 => Some(S140_V7),
        _ => None,
    }
}

/// What the caller expects the updater to be.
#[derive(Debug)]
pub struct Expect<'a> {
    /// The board the package is for.
    pub board: Board,
    /// The bootloader version INFO_UF2.TXT shows after the update (`0.9.2-OTAFIX2.3-BP1.4`).
    pub version: &'a str,
    /// The Board-ID INFO_UF2.TXT shows.
    pub board_id: &'a str,
    /// The SoftDevice of the build (`S140 6.1.1`); it must be the board's.
    pub softdevice: &'a str,
}

fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// Whether `text` is in the image, followed by a byte that ends a text field.
pub(crate) fn has_field(image: &[u8], text: &str, ends: &[u8]) -> bool {
    let n = text.as_bytes();
    image
        .windows(n.len() + 1)
        .any(|w| &w[..n.len()] == n && ends.contains(&w[n.len()]))
}

/// A printable token (letters, digits, `.`, `_`, `-`, space) of 1 to 64 bytes.
fn plain(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" ._-".contains(&b))
}

/// The bootloader image of the updater `uf2`: bytes from 0xF4000 to the end of its last block.
///
/// # Errors
///
/// The file is not a well formed updater: a block with bad magic, family, numbering or size, a
/// block outside the MBR, the bootloader window and the UICR words, overlapping blocks, no
/// bootloader block, no UICR block or UICR words that do not name 0xF4000 and 0xFE000.
pub fn bootloader_image(uf2: &[u8]) -> Result<Vec<u8>> {
    let bad = |m: String| Error::from(format!("updater UF2: {m}"));
    if uf2.is_empty() || !uf2.len().is_multiple_of(BLOCK) || uf2.len() / BLOCK > MAX_BLOCKS {
        return Err(bad(format!(
            "size {} is not 1..={MAX_BLOCKS} blocks",
            uf2.len()
        )));
    }
    let count = uf2.len() / BLOCK;
    let mut image = vec![0xFFu8; (MBR_PARAMS - BL_START) as usize];
    let mut covered = vec![false; image.len()];
    let (mut top, mut uicr_ok) = (0usize, false);
    for (n, b) in uf2.as_chunks::<BLOCK>().0.iter().enumerate() {
        if le32(b, 0) != MAGIC0 || le32(b, 4) != MAGIC1 || le32(b, 508) != MAGIC_END {
            return Err(bad(format!("block {n} has bad magic")));
        }
        let (flags, addr, len) = (le32(b, 8), le32(b, 12), le32(b, 16) as usize);
        if flags != FLAG_FAMILY || le32(b, 28) != FAMILY_BOOTLOADER {
            return Err(bad(format!("block {n} is not a bootloader update block")));
        }
        if le32(b, 20) as usize != n || le32(b, 24) as usize != count {
            return Err(bad(format!("block {n} is not numbered {n} of {count}")));
        }
        if len == 0 || len > MAX_PAYLOAD {
            return Err(bad(format!("block {n} has payload size {len}")));
        }
        let data = &b[32..32 + len];
        let end = u64::from(addr) + len as u64;
        if end <= u64::from(MBR_END) {
            // The MBR is not part of a bootloader update (the bootloader skips it too).
        } else if addr >= BL_START && end <= u64::from(MBR_PARAMS) {
            let at = (addr - BL_START) as usize;
            if covered[at..at + len].iter().any(|&c| c) {
                return Err(bad(format!("block {n} overlaps another")));
            }
            covered[at..at + len].fill(true);
            image[at..at + len].copy_from_slice(data);
            top = top.max(at + len);
        } else if addr >= UICR && end <= u64::from(UICR_END) {
            // The words that locate the bootloader, in the block that starts at the UICR.
            if addr == UICR && len > 0x18 + 3 {
                if le32(data, 0x14) != BL_START || le32(data, 0x18) != MBR_PARAMS {
                    return Err(bad(
                        "the UICR does not name the bootloader at 0xF4000".into()
                    ));
                }
                uicr_ok = true;
            }
        } else {
            return Err(bad(format!("block {n} writes {addr:#x}..{end:#x}")));
        }
    }
    if top == 0 {
        return Err(bad("no bootloader block".into()));
    }
    if !uicr_ok {
        return Err(bad("no UICR block".into()));
    }
    // Whole words, as the bootloader requires.
    image.truncate(top.next_multiple_of(4));
    Ok(image)
}

/// Builds the DFU package of the updater `uf2` for `expect.board`, member names `<stem>.*`.
///
/// # Errors
///
/// `expect.board` has no SoftDevice DFU path or `expect.softdevice` is not the board's; the
/// version, Board-ID or SoftDevice are not plain text or are not in the bootloader image; `stem`
/// is not a plain name; or `uf2` is not a well formed updater (see [`bootloader_image`]).
pub fn pack(uf2: &[u8], expect: &Expect<'_>, stem: &str) -> Result<Vec<u8>> {
    let (sd, image) = checked_image(uf2, expect, stem)?;
    // The SoftDevice version line of the bootloader.
    require_field(
        &image,
        &format!("{} {}", expect.version, sd.text.to_ascii_lowercase()),
        b"\0\r\n ",
    )?;
    dfu_pkg::genpkg_for(Kind::Bootloader, stem, sd.fwid, &image)
}

/// Refuses an image that does not carry `text` followed by one of `ends`.
pub(crate) fn require_field(image: &[u8], text: &str, ends: &[u8]) -> Result<()> {
    if has_field(image, text, ends) {
        return Ok(());
    }
    Err(Error::from(format!(
        "updater UF2: the bootloader image does not say `{text}`"
    )))
}

/// What every bootloader updater must pass, whatever the bootloader: a plain `stem`, the board's
/// own SoftDevice, a well formed UF2 and an image that says the Board-ID and version. Returns
/// the SoftDevice and the image.
pub(crate) fn checked_image(
    uf2: &[u8],
    expect: &Expect<'_>,
    stem: &str,
) -> Result<(SoftDevice, Vec<u8>)> {
    if stem.is_empty()
        || stem.len() > 96
        || !stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return Err(Error::from(format!("`{stem}` is not a plain package name")));
    }
    let sd = board_softdevice(expect.board).ok_or_else(|| {
        Error::from(format!(
            "{} has no SoftDevice DFU path",
            expect.board.name()
        ))
    })?;
    if expect.softdevice != sd.text {
        return Err(Error::from(format!(
            "{} runs {} (EmberMesh app base), but this bootloader is built for {}",
            expect.board.name(),
            sd.text,
            expect.softdevice
        )));
    }
    for (what, v) in [("version", expect.version), ("board id", expect.board_id)] {
        if !plain(v) {
            return Err(Error::from(format!("{what} `{v}` is not plain text")));
        }
    }
    let image = bootloader_image(uf2)?;
    // The strings INFO_UF2.TXT is built from.
    require_field(&image, &format!("Board-ID: {}", expect.board_id), b"\r\n\0")?;
    require_field(
        &image,
        &format!("UF2 Bootloader {}", expect.version),
        b" \0",
    )?;
    Ok((sd, image))
}

/// Reads `uf2_path`, builds the package and writes it to `out` (which must not exist).
///
/// # Errors
///
/// Any error of [`pack`], an unreadable input or an existing or unwritable output.
pub fn pack_file(uf2_path: &Path, expect: &Expect<'_>, out: &Path) -> Result<()> {
    write_package(uf2_path, expect.board, out, |uf2, stem| {
        pack(uf2, expect, stem)
    })
}

/// Reads `uf2_path`, makes the package with `pack` (given the file and the member stem) and
/// writes it to `out`, which must be a new `*.zip`.
pub(crate) fn write_package(
    uf2_path: &Path,
    board: Board,
    out: &Path,
    pack: impl FnOnce(&[u8], &str) -> Result<Vec<u8>>,
) -> Result<()> {
    let stem = out
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_suffix(".zip"))
        .ok_or_else(|| Error::from("the output must be a *.zip file name"))?;
    let uf2 =
        std::fs::read(uf2_path).map_err(|e| Error::from(format!("{}: {e}", uf2_path.display())))?;
    let zip = pack(&uf2, stem)?;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(out)
        .map_err(|e| Error::from(format!("{}: {e}", out.display())))?;
    std::io::Write::write_all(&mut f, &zip)?;
    println!(
        "{}: {} bytes, bootloader image {} bytes, sd_req {:#06x}",
        out.display(),
        zip.len(),
        bootloader_image(&uf2)?.len(),
        board_softdevice(board).map_or(0, |s| s.fwid)
    );
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
        hay.windows(needle.len()).position(|w| w == needle)
    }

    /// One UF2 block.
    pub(crate) fn block(n: usize, of: usize, addr: u32, data: &[u8]) -> Vec<u8> {
        let mut b = vec![0u8; BLOCK];
        let words = [
            MAGIC0,
            MAGIC1,
            FLAG_FAMILY,
            addr,
            data.len() as u32,
            n as u32,
            of as u32,
            FAMILY_BOOTLOADER,
        ];
        for (i, w) in words.iter().enumerate() {
            b[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        b[32..32 + data.len()].copy_from_slice(data);
        b[508..].copy_from_slice(&MAGIC_END.to_le_bytes());
        b
    }

    const TEXT: &[u8] =
        b"UF2 Bootloader 1.2.3-X lib/nrfx\0Board-ID: Test-Board\r\n\x001.2.3-X s140 6.1.1\0";

    /// A small updater: MBR, bootloader text at 0xF4000, a gap, config at 0xFD800, UICR.
    fn updater() -> Vec<u8> {
        updater_with(TEXT)
    }

    /// The same updater with `TEXT` replaced by `strings`.
    pub(crate) fn updater_with(strings: &[u8]) -> Vec<u8> {
        let mut text = strings.to_vec();
        text.resize(256, 0x11);
        let mut uicr = vec![0xFFu8; 256];
        uicr[0x14..0x18].copy_from_slice(&BL_START.to_le_bytes());
        uicr[0x18..0x1C].copy_from_slice(&MBR_PARAMS.to_le_bytes());
        let parts: Vec<(u32, Vec<u8>)> = vec![
            (0, vec![0xAA; 256]),
            (BL_START, text),
            (BL_START + 0x100, vec![0x22; 256]),
            (0xF_D800, vec![0x33; 256]),
            (UICR, uicr),
        ];
        let n = parts.len();
        parts
            .iter()
            .enumerate()
            .flat_map(|(i, (a, d))| block(i, n, *a, d))
            .collect()
    }

    fn expect() -> Expect<'static> {
        Expect {
            board: Board::HeltecT1,
            version: "1.2.3-X",
            board_id: "Test-Board",
            softdevice: "S140 6.1.1",
        }
    }

    #[test]
    fn the_image_runs_from_0xf4000_to_the_last_block_with_ff_gaps() {
        let img = bootloader_image(&updater()).unwrap();
        assert_eq!(img.len(), 0xF_D900 - BL_START as usize);
        assert_eq!(&img[..TEXT.len()], TEXT);
        assert_eq!(img[0x200], 0xFF, "a gap reads as erased flash");
        assert_eq!(img[0x100], 0x22);
        assert_eq!(img[0x9800], 0x33);
        assert_eq!(img.len() % 4, 0);
    }

    #[test]
    fn pack_makes_a_bootloader_package_for_the_boards_softdevice() {
        let zip = pack(&updater(), &expect(), "t1_update").unwrap();
        // Member names and the init packet: device 0x52, the unlock revision, sd_req 0xB6.
        let s = String::from_utf8_lossy(&zip);
        for name in ["manifest.json", "t1_update.dat", "t1_update.bin"] {
            assert!(s.contains(name), "{name}");
        }
        assert!(s.contains("\"bootloader\": {"));
        assert!(s.contains("\"device_revision\": 52840"));
        let img = bootloader_image(&updater()).unwrap();
        let dat = dfu_pkg::init_packet_for(Kind::Bootloader, 0x00B6, &img);
        assert!(find(&zip, &dat).is_some());
        assert_eq!(&dat[10..12], &[0xB6, 0]);
    }

    #[test]
    fn a_softdevice_that_is_not_the_boards_is_refused() {
        let mut e = expect();
        e.softdevice = "S140 7.3.0";
        let err = pack(&updater(), &e, "x").unwrap_err().to_string();
        assert!(err.contains("runs S140 6.1.1"), "{err}");
        e.board = Board::Xiao54;
        assert!(pack(&updater(), &e, "x").is_err());
    }

    #[test]
    fn the_image_must_say_what_the_caller_says() {
        for (id, ver) in [("Other", "1.2.3-X"), ("Test-Board", "9.9.9")] {
            let mut e = expect();
            (e.board_id, e.version) = (id, ver);
            let err = pack(&updater(), &e, "x").unwrap_err().to_string();
            assert!(err.contains("does not say"), "{err}");
        }
        // A prefix of the real id is not the id.
        let mut e = expect();
        e.board_id = "Test-Boar";
        assert!(pack(&updater(), &e, "x").is_err());
        e.board_id = "bad\nid";
        assert!(pack(&updater(), &e, "x").is_err());
    }

    #[test]
    fn plain_names_only() {
        for s in ["", "a/b", "a b", "../x", "a\0"] {
            assert!(pack(&updater(), &expect(), s).is_err(), "{s:?}");
        }
    }

    #[test]
    fn malformed_updaters_are_refused() {
        let good = updater();
        assert!(bootloader_image(&[]).is_err());
        assert!(bootloader_image(&good[..good.len() - 1]).is_err());
        let corrupt = |at: usize, v: u8| {
            let mut u = good.clone();
            u[at] ^= v;
            u
        };
        // Bad start magic, end magic, family, block number, count of blocks.
        for at in [0, 508, 28, 20, 24] {
            assert!(bootloader_image(&corrupt(at, 1)).is_err(), "byte {at}");
        }
        // Payload size 0 and above 476.
        for len in [0u32, 477, 512] {
            let mut u = good.clone();
            u[16..20].copy_from_slice(&len.to_le_bytes());
            assert!(bootloader_image(&u).is_err(), "len {len}");
        }
        // Flags without the family bit.
        let mut u = good.clone();
        u[9] = 0;
        assert!(bootloader_image(&u).is_err());
    }

    #[test]
    fn blocks_outside_the_windows_are_refused() {
        let bad_addrs = [
            0x1000u32,   // just above the MBR, the SoftDevice
            0x2_6000,    // the application
            0xF_3F00,    // ends inside the bootloader window start
            0xF_DF80,    // runs into the MBR parameter page
            0xF_E000,    // the MBR parameters
            0xF_F000,    // the bootloader settings
            0x1000_1100, // past the UICR words
            0x1000_0F00,
            0xFFFF_FF80,
        ];
        for addr in bad_addrs {
            let mut u = updater();
            let extra = block(5, 6, addr, &[0u8; 256]);
            for b in u.as_chunks_mut::<BLOCK>().0 {
                b[24..28].copy_from_slice(&6u32.to_le_bytes());
            }
            u.extend(extra);
            assert!(bootloader_image(&u).is_err(), "{addr:#x}");
        }
    }

    #[test]
    fn overlapping_blocks_are_refused() {
        let mut u = updater();
        for b in u.as_chunks_mut::<BLOCK>().0 {
            b[24..28].copy_from_slice(&6u32.to_le_bytes());
        }
        u.extend(block(5, 6, BL_START + 0x80, &[0u8; 256]));
        assert!(
            bootloader_image(&u)
                .unwrap_err()
                .to_string()
                .contains("overlaps")
        );
    }

    #[test]
    fn the_uicr_must_name_the_bootloader() {
        for (off, val) in [(0x14, 0xF_8000u32), (0x18, 0xF_F000)] {
            let mut u = updater();
            let at = 4 * BLOCK + 32 + off;
            u[at..at + 4].copy_from_slice(&val.to_le_bytes());
            assert!(bootloader_image(&u).is_err(), "{off:#x}");
        }
        // No UICR block, no bootloader block.
        assert!(bootloader_image(&updater()[..4 * BLOCK]).is_err());
        let only_uicr = [block(0, 2, 0, &[0; 256]), block(1, 2, UICR, &[0; 256])].concat();
        assert!(bootloader_image(&only_uicr).is_err());
    }

    #[test]
    fn pack_file_refuses_to_overwrite() {
        let dir = std::env::temp_dir().join(format!("xtask-otafix-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (src, out) = (dir.join("u.uf2"), dir.join("t1_update.zip"));
        std::fs::write(&src, updater()).unwrap();
        pack_file(&src, &expect(), &out).unwrap();
        assert!(pack_file(&src, &expect(), &out).is_err());
        assert!(pack_file(&src, &expect(), &dir.join("noext")).is_err());
        assert!(pack_file(&dir.join("missing"), &expect(), &dir.join("m.zip")).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
