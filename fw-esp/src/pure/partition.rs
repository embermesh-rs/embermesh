//! The ESP32-S3 flash windows the firmware owns, and a reader for ESP-IDF partition table CSVs
//! (`fw-esp/partitions/*.csv`, which espflash turns into the on-flash table). Pure.
//!
//! The board specs take their bond and littlefs windows from the constants here, and the host
//! tests check them against the CSVs, so the image and the table it is flashed with cannot drift.

/// A flash window: the partition label and its place in flash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Part {
    /// The partition table label.
    pub label: &'static str,
    /// Offset from the start of flash, bytes.
    pub offset: u32,
    /// Length, bytes.
    pub len: u32,
}

impl Part {
    /// End of the window (exclusive), or `None` if it would pass 4 GiB.
    pub const fn end(&self) -> Option<u32> {
        self.offset.checked_add(self.len)
    }

    /// Whether a table row with this `offset` and `len` is exactly this window.
    pub const fn matches(&self, offset: u32, len: u32) -> bool {
        self.offset == offset && self.len == len
    }
}

/// Erase sector of the ESP32-S3 flash, bytes.
pub const SECTOR: u32 = 0x1000;
/// Length of the bond window on every board (A/B slots of the bond store, 4 sectors).
pub const BONDS_LEN: u32 = 0x4000;
/// Length of the littlefs window on every board (96 blocks of 4 KiB, ZephCore's `lfs_partition`).
pub const LFS_LEN: u32 = 0x6_0000;

/// The XIAO ESP32-S3 bond window: ZephCore's `storage_partition` (the Zephyr settings NVS).
pub const XIAO_ESP32S3_BONDS: Part = Part {
    label: "bonds",
    offset: 0x39_C000,
    len: BONDS_LEN,
};
/// The XIAO ESP32-S3 littlefs window: ZephCore's `lfs_partition`.
pub const XIAO_ESP32S3_LFS: Part = Part {
    label: "lfs",
    offset: 0x3A_0000,
    len: LFS_LEN,
};
/// The RAK3112 bond window (ZephCore's 16 MB map).
pub const RAK3112_BONDS: Part = Part {
    label: "bonds",
    offset: 0xF9_C000,
    len: BONDS_LEN,
};
/// The RAK3112 littlefs window (ZephCore's 16 MB map).
pub const RAK3112_LFS: Part = Part {
    label: "lfs",
    offset: 0xFA_0000,
    len: LFS_LEN,
};

/// One row of a partition table CSV.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Row<'a> {
    /// Name.
    pub label: &'a str,
    /// Type (`app`, `data` or a number).
    pub kind: &'a str,
    /// Subtype (`factory`, `nvs`, `littlefs`, ...).
    pub subtype: &'a str,
    /// Offset, bytes.
    pub offset: u32,
    /// Size, bytes.
    pub len: u32,
}

/// Why a CSV line was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CsvError {
    /// Fewer than five fields on line `line` (1-based).
    MissingField {
        /// Line number, 1-based.
        line: usize,
    },
    /// The offset or size on line `line` is empty (espflash would place it itself; the firmware's
    /// tables give every row explicitly) or not a number.
    BadNumber {
        /// Line number, 1-based.
        line: usize,
    },
}

/// Parses a number as ESP-IDF tables write them: `0x` hex, or decimal with an optional `K` or
/// `M` suffix.
pub fn parse_num(s: &str) -> Option<u32> {
    let s = s.trim();
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        return u32::from_str_radix(hex, 16).ok();
    }
    let (digits, mult) = match s.as_bytes().last()? {
        b'K' | b'k' => (&s[..s.len() - 1], 1024),
        b'M' | b'm' => (&s[..s.len() - 1], 1024 * 1024),
        _ => (s, 1),
    };
    digits.parse::<u32>().ok()?.checked_mul(mult)
}

/// Parses one CSV line: `None` for a blank or comment line. A `#` starts a comment anywhere.
pub fn parse_line(line_no: usize, line: &str) -> Option<Result<Row<'_>, CsvError>> {
    let line = line.split('#').next().unwrap_or("").trim();
    if line.is_empty() {
        return None;
    }
    let mut f = line.split(',').map(str::trim);
    let mut next = || f.next();
    let (Some(label), Some(kind), Some(subtype), Some(offset), Some(len)) =
        (next(), next(), next(), next(), next())
    else {
        return Some(Err(CsvError::MissingField { line: line_no }));
    };
    let (Some(offset), Some(len)) = (parse_num(offset), parse_num(len)) else {
        return Some(Err(CsvError::BadNumber { line: line_no }));
    };
    Some(Ok(Row {
        label,
        kind,
        subtype,
        offset,
        len,
    }))
}

/// The rows of a CSV table, in order, with their errors.
pub fn rows(csv: &str) -> impl Iterator<Item = Result<Row<'_>, CsvError>> {
    csv.lines()
        .enumerate()
        .filter_map(|(i, l)| parse_line(i + 1, l))
}

/// The row labelled `label`, if the table has it; the first error if the table does not parse.
///
/// # Errors
///
/// [`CsvError`] of the first bad line.
pub fn find<'a>(csv: &'a str, label: &str) -> Result<Option<Row<'a>>, CsvError> {
    for r in rows(csv) {
        let r = r?;
        if r.label == label {
            return Ok(Some(r));
        }
    }
    Ok(None)
}

// --- the table on the chip against the board's windows ------------------------------------------

/// One entry of the partition table read from the chip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry<'a> {
    /// Label.
    pub label: &'a str,
    /// Offset, bytes.
    pub offset: u32,
    /// Length, bytes.
    pub len: u32,
}

/// Why the table on the chip does not carry a board's windows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayoutFault {
    /// No entry has this label.
    Missing(&'static str),
    /// An entry with this label is not the window, the window is not sector aligned or does not
    /// fit the flash, or another entry overlaps it.
    Mismatch(&'static str),
}

/// Whether `[a, a + a_len)` and `[b, b + b_len)` share a byte.
const fn overlaps(a: u32, a_len: u32, b: u32, b_len: u32) -> bool {
    if a_len == 0 || b_len == 0 {
        return false;
    }
    let a_end = a as u64 + a_len as u64;
    let b_end = b as u64 + b_len as u64;
    (a as u64) < b_end && (b as u64) < a_end
}

/// Checks the table `entries` against the `bonds` and `lfs` windows of a board with `flash_size`
/// bytes of flash.
///
/// Each window must have an entry with its label at exactly its offset and length (every entry
/// of that label, so a duplicate with other bounds fails), lie sector aligned inside the flash,
/// and be overlapped by no other entry: a foreign image whose application spans the window is a
/// mismatch even if a row of the right name exists.
///
/// # Errors
///
/// [`LayoutFault`] naming the window.
pub fn check_layout<'a, I>(
    bonds: Part,
    lfs: Part,
    flash_size: u32,
    entries: I,
) -> Result<(), LayoutFault>
where
    I: Iterator<Item = Entry<'a>> + Clone,
{
    for w in [bonds, lfs] {
        let fits = w.end().is_some_and(|e| e <= flash_size)
            && w.offset.is_multiple_of(SECTOR)
            && w.len.is_multiple_of(SECTOR)
            && w.len != 0;
        if !fits {
            return Err(LayoutFault::Mismatch(w.label));
        }
        let mut found = false;
        for e in entries.clone() {
            if e.label == w.label {
                if !w.matches(e.offset, e.len) {
                    return Err(LayoutFault::Mismatch(w.label));
                }
                found = true;
            } else if overlaps(w.offset, w.len, e.offset, e.len) {
                return Err(LayoutFault::Mismatch(w.label));
            }
        }
        if !found {
            return Err(LayoutFault::Missing(w.label));
        }
    }
    Ok(())
}

// --- ranges inside a window ----------------------------------------------------------------------

/// Why an access to a window was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RangeFault {
    /// The range is not inside the window.
    OutOfRange,
    /// The offset or length is not a multiple of the operation's unit.
    Misaligned,
}

/// Checks that `[off, off + len)` lies inside a window of `win_len` bytes.
fn in_window(win_len: u32, off: u32, len: usize) -> Result<(), RangeFault> {
    let len = u64::try_from(len).map_err(|_| RangeFault::OutOfRange)?;
    match u64::from(off).checked_add(len) {
        Some(end) if end <= u64::from(win_len) => Ok(()),
        _ => Err(RangeFault::OutOfRange),
    }
}

/// A read of `len` bytes at `off` in a window of `win_len` bytes.
///
/// # Errors
///
/// [`RangeFault::OutOfRange`] if it passes the window.
pub fn check_read(win_len: u32, off: u32, len: usize) -> Result<(), RangeFault> {
    in_window(win_len, off, len)
}

/// A program of `len` bytes at `off`; both must be multiples of `prog`.
///
/// # Errors
///
/// [`RangeFault::OutOfRange`] if it passes the window (checked first),
/// [`RangeFault::Misaligned`] if `off` or `len` is not a multiple of `prog`.
pub fn check_write(win_len: u32, prog: u32, off: u32, len: usize) -> Result<(), RangeFault> {
    in_window(win_len, off, len)?;
    if prog == 0 || !off.is_multiple_of(prog) || !len.is_multiple_of(prog as usize) {
        return Err(RangeFault::Misaligned);
    }
    Ok(())
}

/// An erase of `len` bytes at `off`; both must be multiples of `block`. `len == 0` is accepted.
///
/// # Errors
///
/// As [`check_write`], with `block` as the unit.
pub fn check_erase(win_len: u32, block: u32, off: u32, len: u32) -> Result<(), RangeFault> {
    in_window(win_len, off, len as usize)?;
    if block == 0 || !off.is_multiple_of(block) || !len.is_multiple_of(block) {
        return Err(RangeFault::Misaligned);
    }
    Ok(())
}

/// A window of the firmware's flash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Window {
    /// The bond store window.
    Bonds,
    /// The `/lfs` window.
    Lfs,
}

/// Where erase block `i` of the fault console's list is: the bond blocks first, then the `/lfs`
/// blocks. Returns the window and the block's offset inside it, or `None` past the last block.
pub const fn data_block(i: u32, bond_blocks: u32, lfs_blocks: u32) -> Option<(Window, u32)> {
    if i < bond_blocks {
        Some((Window::Bonds, i * SECTOR))
    } else if i - bond_blocks < lfs_blocks {
        Some((Window::Lfs, (i - bond_blocks) * SECTOR))
    } else {
        None
    }
}

#[cfg(all(test, not(target_os = "none")))]
mod tests {
    use super::*;

    #[test]
    fn numbers() {
        assert_eq!(parse_num("0x9000"), Some(0x9000));
        assert_eq!(parse_num(" 0X1C6000 "), Some(0x1C_6000));
        assert_eq!(parse_num("24K"), Some(24 * 1024));
        assert_eq!(parse_num("1M"), Some(1 << 20));
        assert_eq!(parse_num("4096"), Some(4096));
        assert_eq!(parse_num(""), None);
        assert_eq!(parse_num("0x"), None);
        assert_eq!(parse_num("12Q"), None);
        assert_eq!(parse_num("0x1_0000_0000"), None);
        assert_eq!(parse_num("5000M"), None);
    }

    #[test]
    fn comments_and_blanks_are_skipped() {
        assert_eq!(parse_line(1, ""), None);
        assert_eq!(parse_line(1, "   # only a comment"), None);
        let r = parse_line(3, "lfs, data, littlefs, 0x3A0000, 0x60000 # note")
            .expect("a row")
            .expect("valid");
        assert_eq!(r.label, "lfs");
        assert_eq!(r.subtype, "littlefs");
        assert!(XIAO_ESP32S3_LFS.matches(r.offset, r.len));
    }

    #[test]
    fn errors_name_the_line() {
        assert_eq!(
            parse_line(7, "nvs, data, nvs, 0x9000"),
            Some(Err(CsvError::MissingField { line: 7 }))
        );
        assert_eq!(
            parse_line(2, "nvs, data, nvs, , 0x6000"),
            Some(Err(CsvError::BadNumber { line: 2 }))
        );
        assert_eq!(
            find("a, data, nvs, zz, 1\nlfs, data, littlefs, 0, 1", "lfs"),
            Err(CsvError::BadNumber { line: 1 })
        );
    }

    #[test]
    fn find_missing_is_none() {
        assert_eq!(find("nvs, data, nvs, 0x9000, 0x6000", "lfs"), Ok(None));
        assert_eq!(find("", "lfs"), Ok(None));
    }

    #[test]
    fn windows_are_sector_aligned_and_disjoint() {
        for (b, l) in [
            (XIAO_ESP32S3_BONDS, XIAO_ESP32S3_LFS),
            (RAK3112_BONDS, RAK3112_LFS),
        ] {
            for p in [b, l] {
                assert_eq!(p.offset % SECTOR, 0, "{p:?}");
                assert_eq!(p.len % SECTOR, 0, "{p:?}");
            }
            // The bond window sits right below /lfs, as in ZephCore's maps.
            assert_eq!(b.end(), Some(l.offset));
        }
        assert_eq!(
            Part {
                label: "x",
                offset: u32::MAX,
                len: 1
            }
            .end(),
            None
        );
    }

    fn table(w: &[(&'static str, u32, u32)]) -> std::vec::Vec<Entry<'static>> {
        w.iter()
            .map(|&(label, offset, len)| Entry { label, offset, len })
            .collect()
    }

    fn xiao(t: &[Entry<'static>]) -> Result<(), LayoutFault> {
        check_layout(
            XIAO_ESP32S3_BONDS,
            XIAO_ESP32S3_LFS,
            0x80_0000,
            t.iter().copied(),
        )
    }

    const XIAO_TABLE: &[(&str, u32, u32)] = &[
        ("nvs", 0x9000, 0x6000),
        ("phy_init", 0xf000, 0x1000),
        ("factory", 0x1_0000, 0x1C_6000),
        ("bonds", 0x39_C000, 0x4000),
        ("lfs", 0x3A_0000, 0x6_0000),
    ];

    #[test]
    fn layout_accepts_the_board_table() {
        assert_eq!(xiao(&table(XIAO_TABLE)), Ok(()));
    }

    #[test]
    fn layout_empty_table_is_missing_bonds() {
        assert_eq!(xiao(&[]), Err(LayoutFault::Missing("bonds")));
    }

    #[test]
    fn layout_missing_lfs() {
        let t = table(&XIAO_TABLE[..4]);
        assert_eq!(xiao(&t), Err(LayoutFault::Missing("lfs")));
    }

    #[test]
    fn layout_moved_or_resized_window_is_a_mismatch() {
        let mut t = table(XIAO_TABLE);
        t[4].offset = 0x3A_1000;
        assert_eq!(xiao(&t), Err(LayoutFault::Mismatch("lfs")));
        let mut t = table(XIAO_TABLE);
        t[3].len = 0x2000;
        assert_eq!(xiao(&t), Err(LayoutFault::Mismatch("bonds")));
    }

    #[test]
    fn layout_duplicate_label_with_other_bounds_is_a_mismatch() {
        let mut t = table(XIAO_TABLE);
        t.push(Entry {
            label: "lfs",
            offset: 0x40_0000,
            len: 0x6_0000,
        });
        assert_eq!(xiao(&t), Err(LayoutFault::Mismatch("lfs")));
    }

    #[test]
    fn layout_overlapping_app_is_a_mismatch() {
        // An Arduino-style table: the app spans the windows, the labelled rows exist anyway.
        let mut t = table(XIAO_TABLE);
        t[2].len = 0x3A_0000;
        assert_eq!(xiao(&t), Err(LayoutFault::Mismatch("bonds")));
    }

    #[test]
    fn layout_window_past_the_flash_is_a_mismatch() {
        let t = table(XIAO_TABLE);
        assert_eq!(
            check_layout(
                XIAO_ESP32S3_BONDS,
                XIAO_ESP32S3_LFS,
                0x3A_0000,
                t.iter().copied()
            ),
            Err(LayoutFault::Mismatch("lfs"))
        );
    }

    #[test]
    fn layout_rak_windows_on_the_xiao_table_are_a_mismatch() {
        let t = table(XIAO_TABLE);
        assert_eq!(
            check_layout(RAK3112_BONDS, RAK3112_LFS, 0x100_0000, t.iter().copied()),
            Err(LayoutFault::Mismatch("bonds"))
        );
    }

    #[test]
    fn overlap_edges() {
        assert!(!overlaps(0, 0x1000, 0x1000, 0x1000));
        assert!(overlaps(0, 0x1001, 0x1000, 0x1000));
        assert!(!overlaps(0, 0, 0, 0x1000));
        assert!(overlaps(u32::MAX, 1, 0xFFFF_0000, 0x1_0000));
    }

    const WIN: u32 = 0x4000;

    #[test]
    fn read_bounds() {
        assert_eq!(check_read(WIN, 0, 0x4000), Ok(()));
        assert_eq!(check_read(WIN, 0x3FFF, 1), Ok(()));
        assert_eq!(check_read(WIN, 0x4000, 0), Ok(()));
        assert_eq!(check_read(WIN, 0x4000, 1), Err(RangeFault::OutOfRange));
        assert_eq!(check_read(WIN, 0, 0x4001), Err(RangeFault::OutOfRange));
        assert_eq!(check_read(WIN, u32::MAX, 2), Err(RangeFault::OutOfRange));
        assert_eq!(check_read(WIN, 1, usize::MAX), Err(RangeFault::OutOfRange));
    }

    #[test]
    fn write_bounds_and_alignment() {
        assert_eq!(check_write(WIN, 16, 0x3FF0, 16), Ok(()));
        assert_eq!(check_write(WIN, 16, 0, 0), Ok(()));
        assert_eq!(
            check_write(WIN, 16, 0x3FF0, 32),
            Err(RangeFault::OutOfRange)
        );
        assert_eq!(check_write(WIN, 16, 8, 16), Err(RangeFault::Misaligned));
        assert_eq!(check_write(WIN, 16, 0, 20), Err(RangeFault::Misaligned));
        // Out of range wins over misaligned, as in `RamBlockDevice`.
        assert_eq!(check_write(WIN, 16, 0x4001, 3), Err(RangeFault::OutOfRange));
        assert_eq!(check_write(WIN, 0, 0, 16), Err(RangeFault::Misaligned));
    }

    #[test]
    fn erase_bounds_and_alignment() {
        assert_eq!(check_erase(WIN, 0x1000, 0, 0x4000), Ok(()));
        assert_eq!(check_erase(WIN, 0x1000, 0x3000, 0x1000), Ok(()));
        assert_eq!(check_erase(WIN, 0x1000, 0x1000, 0), Ok(()));
        assert_eq!(
            check_erase(WIN, 0x1000, 0x3000, 0x2000),
            Err(RangeFault::OutOfRange)
        );
        assert_eq!(
            check_erase(WIN, 0x1000, 0x800, 0x1000),
            Err(RangeFault::Misaligned)
        );
        assert_eq!(
            check_erase(WIN, 0x1000, 0, 0x800),
            Err(RangeFault::Misaligned)
        );
        assert_eq!(
            check_erase(WIN, 0x1000, u32::MAX - 0xFFF, 0x1000),
            Err(RangeFault::OutOfRange)
        );
    }

    #[test]
    fn data_block_index_range() {
        assert_eq!(data_block(0, 4, 96), Some((Window::Bonds, 0)));
        assert_eq!(data_block(3, 4, 96), Some((Window::Bonds, 0x3000)));
        assert_eq!(data_block(4, 4, 96), Some((Window::Lfs, 0)));
        assert_eq!(data_block(99, 4, 96), Some((Window::Lfs, 95 * 0x1000)));
        assert_eq!(data_block(100, 4, 96), None);
        assert_eq!(data_block(u32::MAX, 4, 96), None);
        assert_eq!(data_block(0, 0, 0), None);
    }

    #[test]
    fn data_blocks_cover_the_windows_exactly() {
        let (b, l) = (BONDS_LEN / SECTOR, LFS_LEN / SECTOR);
        assert_eq!(b + l, 100);
        assert!(data_block(b + l - 1, b, l).is_some());
        assert!(data_block(b + l, b, l).is_none());
    }
}
