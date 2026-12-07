//! ESP-IDF images for the ESP32-S3: merged images (bootloader at 0, partition table at 0x8000,
//! the app in its slot) and app images alone, which go to an app slot of the node's own table.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::bytes::{idx, le16, le32, slice};
use crate::sha256::sha256;
use crate::{BoardSpec, Code, Confirm, Format, NodeFacts, Plan, Region, Step, Verdict};

/// First byte of an ESP-IDF image.
pub(crate) const MAGIC: u8 = 0xE9;
/// The image header plus its extended header.
const HEADER_LEN: usize = 24;
/// Byte of the header holding the SPI mode in its low and the flash size in its high nibble.
const FLASH_SIZE_AT: usize = 3;
const CHIP_ID_AT: usize = 12;
/// The chip id of the ESP32-S3.
const CHIP_ESP32S3: u16 = 9;
/// The app descriptor follows the first segment header.
const APP_DESC_AT: usize = 0x20;
const APP_DESC_MAGIC: u32 = 0xABCD_5432;
/// Where the partition table lives, and its size.
const TABLE_ADDR: usize = 0x8000;
const TABLE_LEN: usize = 0x1000;
const ENTRY_LEN: usize = 32;
const ENTRY_MAGIC: [u8; 2] = [0xAA, 0x50];
/// The ESP-IDF bootloader reads at most this many entries (0xC00 bytes) of the table.
const MAX_ENTRIES: usize = 96;
/// No partition may start below the end of the table.
const ROWS_FROM: u32 = 0x9000;
/// Partitions are erased in 4 KiB sectors; app partitions are 64 KiB aligned (MMU pages).
const SECTOR: u32 = 0x1000;
const APP_ALIGN: u32 = 0x1_0000;
/// Where an `otadata` row may be for xtask to erase it: between the partition table and the
/// first app slot (the bound of xtask's `check_otadata_window`).
const OTADATA_AREA: Region = Region::new(0x9000, 0x7000);
const TYPE_APP: u8 = 0;
const TYPE_DATA: u8 = 1;
const SUB_FACTORY: u8 = 0x00;
const SUB_OTA_0: u8 = 0x10;
const SUB_OTADATA: u8 = 0x00;
/// The subtypes of EmberMesh's `bonds` (`undefined`) and `lfs` (`littlefs`) partitions.
const SUB_UNDEFINED: u8 = 0x06;
const SUB_LITTLEFS: u8 = 0x83;
/// Header byte giving the number of segments, and the most the ESP-IDF loader accepts.
const SEGMENT_COUNT_AT: usize = 1;
const MAX_SEGMENTS: u8 = 16;
const SEGMENT_HEADER_LEN: usize = 8;
/// Header byte that says a SHA-256 of the image follows the checksum.
const HASH_APPENDED_AT: usize = 23;
const HASH_LEN: usize = 32;
const CHECKSUM_SEED: u8 = 0xEF;

/// One row of an ESP-IDF partition table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Row<'a> {
    ty: u8,
    sub: u8,
    region: Region,
    label: &'a [u8],
}

/// Merged or app alone: a merged image has a partition table at 0x8000 and no app descriptor at
/// its start (it starts with the bootloader). Anything else is treated as an app.
pub(crate) fn classify(image: &[u8]) -> Format {
    let desc = le32(image, APP_DESC_AT) == Some(APP_DESC_MAGIC);
    let table = image.get(TABLE_ADDR..TABLE_ADDR + 2) == Some(&ENTRY_MAGIC[..]);
    if !desc && table {
        Format::EspMerged
    } else {
        Format::EspApp
    }
}

/// Applies the ESP32-S3 rules.
pub(crate) fn check(
    board: &BoardSpec,
    image: &[u8],
    format: Format,
    node: &NodeFacts<'_>,
    v: &mut Verdict,
) -> Option<Plan> {
    let (Some(chip), Some(&size_byte)) = (
        le16(image, CHIP_ID_AT).filter(|_| image.len() >= HEADER_LEN),
        image.get(FLASH_SIZE_AT),
    ) else {
        v.refuse(
            Code::EspAppHeader,
            format!(
                "the image header is cut off at {} bytes, want {HEADER_LEN}",
                image.len()
            ),
        );
        return None;
    };
    if chip != CHIP_ESP32S3 {
        v.refuse(
            Code::EspChipId,
            format!("the header has chip id {chip}, want {CHIP_ESP32S3} (ESP32-S3)"),
        );
        return None;
    }
    check_flash_size(board, size_byte >> 4, v);
    let len = match u32::try_from(image.len()) {
        Ok(n) if n <= board.flash_size => n,
        _ => {
            v.refuse(
                Code::TooBig,
                format!(
                    "{} bytes, the flash of {} has {:#x}",
                    image.len(),
                    board.name,
                    board.flash_size
                ),
            );
            return None;
        }
    };
    let plan = match format {
        Format::EspMerged => merged(board, image, len, v),
        _ => app(board, image, len, node, v),
    };
    if plan.is_some() {
        // Both ESP32-S3 boards take the same images with the same stock partition table, so
        // nothing in the image tells a RAK3112 build from a XIAO one.
        v.board_not_in_image(format!(
            "an ESP-IDF image does not say which board it is for; check it was built for {}",
            board.name
        ));
    }
    plan
}

fn check_flash_size(board: &BoardSpec, code: u8, v: &mut Verdict) {
    let Some(size) = (code <= 7).then(|| 0x10_0000u32 << code) else {
        v.refuse(
            Code::EspFlashSize,
            format!("the header has flash size code {code}, which is not a size"),
        );
        return;
    };
    if size > board.flash_size {
        v.refuse(
            Code::EspFlashSize,
            format!(
                "the header asks for {size:#x} bytes of flash, {} has {:#x}",
                board.name, board.flash_size
            ),
        );
    } else if size < board.flash_size {
        v.warn(
            Code::EspFlashSmaller,
            format!(
                "the header says {size:#x} bytes of flash, {} has {:#x}; the firmware uses \
                 only the first {size:#x}",
                board.name, board.flash_size
            ),
        );
    }
}

fn merged(board: &BoardSpec, image: &[u8], len: u32, v: &mut Verdict) -> Option<Plan> {
    let table = image
        .get(TABLE_ADDR..image.len().min(TABLE_ADDR + TABLE_LEN))
        .unwrap_or(&[]);
    let rows = match parse_table(table, board.flash_size) {
        Ok(r) => r,
        Err(d) => {
            v.refuse(
                Code::EspTable,
                format!("the partition table at 0x8000: {d}"),
            );
            return None;
        }
    };
    let Some(slot) = boot_slot(&rows) else {
        v.refuse(
            Code::EspTable,
            "the partition table has no factory or ota_0 app partition".into(),
        );
        return None;
    };
    let app = idx(slot.addr).and_then(|at| image.get(at..)).unwrap_or(&[]);
    let is_app = app.first() == Some(&MAGIC)
        && le16(app, CHIP_ID_AT) == Some(CHIP_ESP32S3)
        && le32(app, APP_DESC_AT) == Some(APP_DESC_MAGIC);
    if !is_app {
        v.refuse(
            Code::EspTable,
            format!("no ESP32-S3 app image at the start of the app partition {slot}"),
        );
        return None;
    }
    // The bootloader must end before the partition table, the app inside its partition.
    let boot = image.get(..image.len().min(TABLE_ADDR)).unwrap_or(&[]);
    if let Err(d) = verify_image(boot) {
        v.refuse(Code::EspImageCorrupt, format!("the bootloader at 0x0: {d}"));
        return None;
    }
    let in_slot = app
        .get(..app.len().min(idx(slot.len).unwrap_or(0)))
        .unwrap_or(&[]);
    if let Err(d) = verify_image(in_slot) {
        v.refuse(
            Code::EspImageCorrupt,
            format!("the app in the partition {slot}: {d}"),
        );
        return None;
    }
    // The image writes [0, len). An otadata row it does not cover keeps the node's old boot
    // selection, which may name a slot this image leaves stale: blank it as well.
    let all = Region::new(0, len);
    let otadata = otadata_row(&rows).filter(|o| !all.contains(o));
    if let Some(o) = otadata
        && !OTADATA_AREA.contains(&o)
    {
        v.refuse(
            Code::EspTable,
            format!("the otadata partition {o} is outside {OTADATA_AREA}"),
        );
        return None;
    }
    warn_under_partition(board, &rows, v);
    v.confirm.push(Confirm::ReplaceBootloader);
    v.warn(
        Code::ReplacesBootloader,
        format!(
            "writes 0x0..{len:#x}: the bootloader at 0x0, the partition table at 0x8000 and the \
             app at {slot}"
        ),
    );
    let mut steps = alloc::vec![Step::WriteBytes {
        addr: 0,
        from: 0,
        len
    }];
    let mut touches = alloc::vec![all];
    if let Some(o) = otadata {
        steps.push(Step::EraseOtadata {
            addr: o.addr,
            len: o.len,
        });
        touches.push(o);
    }
    Some(Plan {
        format: Format::EspMerged,
        steps,
        touches,
    })
}

fn app(
    board: &BoardSpec,
    image: &[u8],
    len: u32,
    node: &NodeFacts<'_>,
    v: &mut Verdict,
) -> Option<Plan> {
    if le32(image, APP_DESC_AT) != Some(APP_DESC_MAGIC) {
        v.refuse(
            Code::EspAppHeader,
            format!(
                "no app descriptor at {APP_DESC_AT:#x} and no partition table at \
                 {TABLE_ADDR:#x}: neither an app nor a merged image"
            ),
        );
        return None;
    }
    if let Err(d) = verify_image(image) {
        v.refuse(Code::EspImageCorrupt, format!("the app image: {d}"));
        return None;
    }
    let Some(table) = node.esp_table else {
        v.needs_node_table = true;
        return None;
    };
    let table = table.get(..TABLE_LEN).unwrap_or(table);
    let refuse = |v: &mut Verdict, why: String| {
        v.refuse(
            Code::EspNodeTable,
            format!("{why}; an app alone cannot be placed, use the -merged.bin"),
        );
    };
    let rows = match parse_table(table, board.flash_size) {
        Ok(r) => r,
        Err(d) => {
            refuse(v, format!("the node's partition table: {d}"));
            return None;
        }
    };
    if is_embermesh(&rows) {
        refuse(
            v,
            "the node's partition table is EmberMesh's (bonds and lfs partitions)".into(),
        );
        return None;
    }
    let Some(slot) = boot_slot(&rows) else {
        refuse(
            v,
            "the node's partition table has no factory or ota_0 app partition".into(),
        );
        return None;
    };
    if len > slot.len {
        v.refuse(
            Code::EspAppSlotSize,
            format!("{len:#x} bytes do not fit the app partition {slot}"),
        );
        return None;
    }
    let otadata = otadata_row(&rows);
    if let Some(o) = otadata
        && !OTADATA_AREA.contains(&o)
    {
        refuse(
            v,
            format!("the node's otadata partition {o} is outside {OTADATA_AREA}"),
        );
        return None;
    }
    warn_under_partition(board, &rows, v);
    let write = Region::new(slot.addr, len);
    let mut steps = alloc::vec![Step::WriteBytes {
        addr: slot.addr,
        from: 0,
        len
    }];
    let mut touches = alloc::vec![write];
    if let Some(o) = otadata {
        steps.push(Step::EraseOtadata {
            addr: o.addr,
            len: o.len,
        });
        touches.push(o);
    }
    Some(Plan {
        format: Format::EspApp,
        steps,
        touches,
    })
}

/// The slot the bootloader starts when `otadata` is blank: `factory`, else `ota_0`.
fn boot_slot(rows: &[Row<'_>]) -> Option<Region> {
    let find = |sub: u8| {
        rows.iter()
            .find(|r| r.ty == TYPE_APP && r.sub == sub)
            .map(|r| r.region)
    };
    find(SUB_FACTORY).or_else(|| find(SUB_OTA_0))
}

/// The `otadata` row, if the table has one (`parse_table` allows at most one).
fn otadata_row(rows: &[Row<'_>]) -> Option<Region> {
    rows.iter()
        .find(|r| r.ty == TYPE_DATA && r.sub == SUB_OTADATA)
        .map(|r| r.region)
}

/// Whether a `bonds` or `lfs` row sits exactly at one of the board's data windows.
/// Whether the table looks like one of EmberMesh's, wherever its windows are (an older or the
/// other board's layout counts too): a row labelled `bonds` or `lfs`, or a data `undefined` row
/// directly below a data `littlefs` row, the shape of EmberMesh's bond store and `/lfs`. Either
/// subtype alone is common in other firmware's tables, so only the pair counts.
fn is_embermesh(rows: &[Row<'_>]) -> bool {
    let labelled = rows.iter().any(|r| matches!(r.label, b"bonds" | b"lfs"));
    let pair = rows
        .iter()
        .filter(|r| r.ty == TYPE_DATA && r.sub == SUB_UNDEFINED)
        .any(|bond| {
            rows.iter().any(|lfs| {
                lfs.ty == TYPE_DATA
                    && lfs.sub == SUB_LITTLEFS
                    && bond.region.end() == u64::from(lfs.region.addr)
            })
        });
    labelled || pair
}

/// Checks the ESP-IDF image at the start of `img` the way the ESP-IDF loader does: the segment
/// list stays inside the input, the XOR checksum (seed 0xEF, over the segment data, in the last
/// byte of the 16-byte-aligned block after the segments) matches, and so does the SHA-256 that
/// follows when header byte 23 is 1. Returns the length of the image; bytes after it are
/// allowed (a merged file pads, a signed image appends a signature block).
pub(crate) fn verify_image(img: &[u8]) -> Result<usize, String> {
    let (Some(&count), Some(&hash_appended)) =
        (img.get(SEGMENT_COUNT_AT), img.get(HASH_APPENDED_AT))
    else {
        return Err(format!("{} bytes, shorter than the header", img.len()));
    };
    if count == 0 || count > MAX_SEGMENTS {
        return Err(format!("{count} segments, want 1 to {MAX_SEGMENTS}"));
    }
    let mut pos = HEADER_LEN;
    let mut sum = CHECKSUM_SEED;
    for i in 0..count {
        let Some(len) = le32(img, pos.saturating_add(4)).and_then(idx) else {
            return Err(format!("segment {i}: the header at {pos:#x} is cut off"));
        };
        let start = pos.saturating_add(SEGMENT_HEADER_LEN);
        let Some(data) = slice(img, start, len) else {
            return Err(format!(
                "segment {i}: {len:#x} bytes at {start:#x} run past the end at {:#x}",
                img.len()
            ));
        };
        sum = data.iter().fold(sum, |s, b| s ^ b);
        pos = start.saturating_add(len);
    }
    // Padding up to the last byte of a 16-byte block, which holds the checksum.
    let at = pos.saturating_add(15 - pos % 16);
    match img.get(at) {
        None => return Err(format!("the checksum at {at:#x} is past the end")),
        Some(&c) if c != sum => return Err(format!("bad checksum at {at:#x}")),
        Some(_) => {}
    }
    let end = at.saturating_add(1);
    if hash_appended != 1 {
        return Ok(end);
    }
    let (Some(body), Some(digest)) = (img.get(..end), slice(img, end, HASH_LEN)) else {
        return Err(format!("the SHA-256 at {end:#x} is past the end"));
    };
    if sha256(body)[..] != *digest {
        return Err(format!("the SHA-256 at {end:#x} does not match"));
    }
    Ok(end.saturating_add(HASH_LEN))
}

fn warn_under_partition(board: &BoardSpec, rows: &[Row<'_>], v: &mut Verdict) {
    for w in board.data {
        if let Some(r) = rows.iter().find(|r| r.region.overlaps(w)) {
            v.warn(
                Code::DataUnderPartition,
                format!(
                    "the partition {} covers the data window {w}; the other firmware may write \
                     there later",
                    r.region
                ),
            );
        }
    }
}

/// Reads the rows of an ESP-IDF partition table, up to the first entry without the entry magic
/// (the MD5 row or erased flash). Every row must be inside `flash`, above the table, sector
/// aligned (64 KiB for apps), not empty, and not overlap another row. The bootloader reads only
/// the first [`MAX_ENTRIES`] entries and takes the last of several matching rows, so a row past
/// that limit, or more than one `factory`, `ota_0` or `otadata` row, makes the table invalid:
/// this crate and the bootloader would choose differently.
pub(crate) fn parse_table(bytes: &[u8], flash: u32) -> Result<Vec<Row<'_>>, String> {
    let mut rows: Vec<Row<'_>> = Vec::new();
    let whole = Region::new(0, flash);
    for (i, e) in bytes.as_chunks::<ENTRY_LEN>().0.iter().enumerate() {
        if e.get(..2) != Some(&ENTRY_MAGIC[..]) {
            break;
        }
        if i >= MAX_ENTRIES {
            return Err(format!(
                "more than {MAX_ENTRIES} entries; the bootloader reads only the first {MAX_ENTRIES}"
            ));
        }
        let (Some(&ty), Some(&sub), Some(addr), Some(len), Some(label)) =
            (e.get(2), e.get(3), le32(e, 4), le32(e, 8), e.get(12..28))
        else {
            return Err(format!("row {i} is cut off"));
        };
        let region = Region::new(addr, len);
        let align = if ty == TYPE_APP { APP_ALIGN } else { SECTOR };
        if len == 0 || addr < ROWS_FROM || !whole.contains(&region) {
            return Err(format!(
                "row {i} at {region} is empty or outside {ROWS_FROM:#x}..{flash:#x}"
            ));
        }
        if addr % align != 0 || len % SECTOR != 0 {
            return Err(format!("row {i} at {region} is not aligned to {align:#x}"));
        }
        if let Some(o) = rows.iter().find(|o| o.region.overlaps(&region)) {
            return Err(format!("row {i} at {region} overlaps {}", o.region));
        }
        let label = label.split(|b| *b == 0).next().unwrap_or(&[]);
        rows.push(Row {
            ty,
            sub,
            region,
            label,
        });
    }
    if rows.is_empty() {
        return Err("no partition entries".into());
    }
    for (ty, sub, name) in [
        (TYPE_APP, SUB_FACTORY, "factory"),
        (TYPE_APP, SUB_OTA_0, "ota_0"),
        (TYPE_DATA, SUB_OTADATA, "otadata"),
    ] {
        let n = rows.iter().filter(|r| r.ty == ty && r.sub == sub).count();
        if n > 1 {
            return Err(format!("{n} {name} partitions, at most 1 allowed"));
        }
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(ty: u8, sub: u8, addr: u32, len: u32, label: &str) -> [u8; 32] {
        let mut e = [0u8; 32];
        e[..2].copy_from_slice(&ENTRY_MAGIC);
        e[2] = ty;
        e[3] = sub;
        e[4..8].copy_from_slice(&addr.to_le_bytes());
        e[8..12].copy_from_slice(&len.to_le_bytes());
        e[12..12 + label.len()].copy_from_slice(label.as_bytes());
        e
    }

    fn table(rows: &[[u8; 32]]) -> Vec<u8> {
        let mut t: Vec<u8> = rows.iter().flatten().copied().collect();
        t.resize(TABLE_LEN, 0xFF);
        t
    }

    #[test]
    fn table_rows_are_bounded() {
        let ok = table(&[row(0, 0x10, 0x10000, 0x10000, "app0")]);
        assert_eq!(parse_table(&ok, 0x80_0000).map(|r| r.len()), Ok(1));
        for bad in [
            row(0, 0x10, 0x10000, 0, "zero"),
            row(1, 2, 0x8000, 0x1000, "low"),
            row(0, 0x10, 0x7F_0000, 0x2_0000, "past"),
            row(0, 0x10, 0x1_1000, 0x1000, "unaligned app"),
            row(1, 2, 0x9800, 0x1000, "unaligned data"),
            row(1, 2, 0x9000, 0x800, "short data"),
            row(1, 2, u32::MAX - 0xFFF, 0x2000, "wraps"),
        ] {
            assert!(parse_table(&table(&[bad]), 0x80_0000).is_err());
        }
        let overlap = table(&[
            row(0, 0x10, 0x10000, 0x20000, "a"),
            row(1, 2, 0x20000, 0x1000, "b"),
        ]);
        assert!(parse_table(&overlap, 0x80_0000).is_err());
        assert!(parse_table(&[], 0x80_0000).is_err());
        assert!(parse_table(&[0xFF; 0x1000], 0x80_0000).is_err());
    }

    #[test]
    fn factory_wins_over_ota_0() {
        let t = table(&[
            row(0, SUB_OTA_0, 0x10000, 0x10000, "ota_0"),
            row(0, SUB_FACTORY, 0x20000, 0x10000, "factory"),
        ]);
        let rows = parse_table(&t, 0x80_0000).expect("valid");
        assert_eq!(boot_slot(&rows), Some(Region::new(0x20000, 0x10000)));
        let t = table(&[row(0, 0x11, 0x10000, 0x10000, "ota_1")]);
        let rows = parse_table(&t, 0x80_0000).expect("valid");
        assert_eq!(boot_slot(&rows), None);
    }

    #[test]
    fn classify_by_descriptor_and_table() {
        let mut img = alloc::vec![0xFFu8; 0x9000];
        img[0] = MAGIC;
        assert_eq!(classify(&img), Format::EspApp);
        img[TABLE_ADDR..TABLE_ADDR + 2].copy_from_slice(&ENTRY_MAGIC);
        assert_eq!(classify(&img), Format::EspMerged);
        img[APP_DESC_AT..APP_DESC_AT + 4].copy_from_slice(&APP_DESC_MAGIC.to_le_bytes());
        assert_eq!(classify(&img), Format::EspApp);
        assert_eq!(classify(&[MAGIC]), Format::EspApp);
    }

    /// An image with the given segment lengths, its checksum, and a SHA-256 when `hash`.
    fn image(segments: &[usize], hash: bool) -> Vec<u8> {
        let mut img = alloc::vec![0u8; HEADER_LEN];
        img[0] = MAGIC;
        img[SEGMENT_COUNT_AT] = segments.len() as u8;
        img[CHIP_ID_AT] = 9;
        img[HASH_APPENDED_AT] = u8::from(hash);
        let mut sum = CHECKSUM_SEED;
        for (n, len) in segments.iter().enumerate() {
            img.extend_from_slice(&0x4200_0000u32.to_le_bytes());
            img.extend_from_slice(&(*len as u32).to_le_bytes());
            for i in 0..*len {
                let b = (i * 31 + n) as u8;
                sum ^= b;
                img.push(b);
            }
        }
        while img.len() % 16 != 15 {
            img.push(0);
        }
        img.push(sum);
        if hash {
            let d = sha256(&img);
            img.extend_from_slice(&d);
        }
        img
    }

    #[test]
    fn well_formed_images_verify() {
        for segs in [&[4][..], &[1, 2, 3], &[0x1000; 16], &[15], &[16], &[0]] {
            for hash in [false, true] {
                let img = image(segs, hash);
                assert_eq!(verify_image(&img), Ok(img.len()), "{segs:?} {hash}");
                // Bytes after the image are allowed and not counted.
                let mut padded = img.clone();
                padded.extend_from_slice(&[0xFF; 100]);
                assert_eq!(verify_image(&padded), Ok(img.len()));
            }
        }
    }

    #[test]
    fn damaged_images_do_not_verify() {
        let good = image(&[0x40, 0x81], true);
        // Every truncation fails.
        for n in 0..good.len() {
            assert!(verify_image(&good[..n]).is_err(), "cut at {n}");
        }
        // Every single-byte change fails: the header and data are under the hash. The one
        // exception is the hash flag itself: cleared, the image is checked by its checksum
        // alone, as the ESP-IDF loader would.
        for at in (0..good.len()).filter(|at| *at != HASH_APPENDED_AT) {
            let mut m = good.clone();
            m[at] ^= 0x10;
            assert!(verify_image(&m).is_err(), "flip at {at}");
        }
        let plain = image(&[0x40], false);
        let mut m = plain.clone();
        m[40] ^= 1;
        assert!(verify_image(&m).is_err(), "checksum");
        let mut m = plain.clone();
        m[SEGMENT_COUNT_AT] = 0;
        assert!(verify_image(&m).is_err(), "no segments");
        m[SEGMENT_COUNT_AT] = 17;
        assert!(verify_image(&m).is_err(), "too many segments");
        let mut m = plain.clone();
        m[28..32].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(verify_image(&m).is_err(), "huge segment");
    }

    #[test]
    fn embermesh_tables_are_known_by_label_or_by_shape() {
        let rows = |t: &[[u8; 32]]| -> Vec<(u8, u8, Region, Vec<u8>)> {
            let t = table(t);
            parse_table(&t, 0x100_0000)
                .expect("valid")
                .iter()
                .map(|r| (r.ty, r.sub, r.region, r.label.to_vec()))
                .collect()
        };
        let check = |t: &[[u8; 32]]| {
            let t = table(t);
            is_embermesh(&parse_table(&t, 0x100_0000).expect("valid"))
        };
        let app = row(0, 0x10, 0x10000, 0x100000, "app");
        assert!(check(&[app, row(1, 0x83, 0x500000, 0x1000, "lfs")]));
        assert!(check(&[app, row(1, 0x82, 0x500000, 0x1000, "bonds")]));
        assert!(check(&[
            app,
            row(1, 0x06, 0x500000, 0x4000, "a"),
            row(1, 0x83, 0x504000, 0x1000, "b"),
        ]));
        // Not adjacent, or one subtype alone: other firmware.
        assert!(!check(&[
            app,
            row(1, 0x06, 0x500000, 0x4000, "a"),
            row(1, 0x83, 0x505000, 0x1000, "b"),
        ]));
        assert!(!check(&[app, row(1, 0x83, 0x500000, 0x1000, "littlefs")]));
        assert!(!check(&[app, row(1, 0x06, 0x500000, 0x1000, "u")]));
        assert_eq!(rows(&[app]).len(), 1);
    }
}
