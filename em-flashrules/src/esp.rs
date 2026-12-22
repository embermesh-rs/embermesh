//! ESP-IDF images for the ESP32-S3: merged images (bootloader at 0, partition table at 0x8000,
//! the app in its slot) and app images alone, which go to an app slot of the node's own table.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::bytes::{idx, le16, le32, slice};
use crate::sha256::sha256;
use crate::{BoardSpec, Chip, Code, Confirm, Format, NodeFacts, Plan, Region, Step, Verdict};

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

/// What a partition table read from a node (or found in a merged image) is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TableKind {
    /// EmberMesh's own table for this board: the rows parse, and the `bonds` and `lfs` rows sit
    /// exactly at the board's data windows, so the node's data survives an EmberMesh flash.
    Ours,
    /// Anything else that holds bytes: another firmware's table, EmberMesh's table of another
    /// board or layout, or garbage. The text says why (offsets and sizes only).
    Foreign(String),
    /// Erased flash: every byte is 0xFF.
    Blank,
}

/// Classifies the partition table `table` (the 0x1000 bytes at 0x8000 of the flash) for `board`.
/// Only the first 0x1000 bytes are looked at. An empty slice, a non-ESP32-S3 board and any table
/// that does not parse are [`TableKind::Foreign`]; this never panics.
pub fn esp_table_kind(board: &BoardSpec, table: &[u8]) -> TableKind {
    if board.chip != Chip::Esp32s3 {
        return TableKind::Foreign(format!("{} is not an ESP32-S3 board", board.name));
    }
    let table = table.get(..TABLE_LEN).unwrap_or(table);
    if table.is_empty() {
        return TableKind::Foreign("no partition table bytes".into());
    }
    if table.iter().all(|b| *b == 0xFF) {
        return TableKind::Blank;
    }
    let rows = match parse_table(table, board.flash_size) {
        Ok(r) => r,
        Err(d) => return TableKind::Foreign(d),
    };
    let window = |ty, sub, label: &[u8], at: Option<&Region>| {
        at.is_some_and(|w| {
            rows.iter()
                .any(|r| r.ty == ty && r.sub == sub && r.label == label && r.region == *w)
        })
    };
    let bonds = window(TYPE_DATA, SUB_UNDEFINED, b"bonds", board.data.first());
    let lfs = window(TYPE_DATA, SUB_LITTLEFS, b"lfs", board.data.get(1));
    if bonds && lfs {
        TableKind::Ours
    } else if is_embermesh(&rows) {
        TableKind::Foreign(format!(
            "EmberMesh-shaped, but its bonds and lfs rows are not at the data windows of {}",
            board.name
        ))
    } else {
        TableKind::Foreign("no bonds and lfs rows at the data windows of the board".into())
    }
}

/// Where the parts of an EmberMesh ESP32-S3 release (`-merged.bin`) go on the flash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EspReleaseLayout {
    /// The bootloader and the partition table, `[0, 0x9000)`; written from the merged image.
    pub boot: Region,
    /// The `ota_0` partition of the table in the merged image: where the app goes.
    pub app_slot: Region,
    /// Where the app image sits in the merged image: it starts at `app_slot.addr` and ends where
    /// the app image ends (its checksum and SHA-256), not at the end of the file, so padding to
    /// the flash size does not change it.
    pub app_in_merged: Region,
    /// The `otadata` partition: blank it so the bootloader starts the new app.
    pub otadata: Region,
}

/// Finds the parts of the merged ESP32-S3 release image `merged` for `board`. It refuses
/// (returns the [`Code`]) unless the partition table at 0x8000 of the image is
/// [`TableKind::Ours`] for the board ([`Code::EspTable`]), the bootloader and the app verify
/// ([`Code::EspImageCorrupt`]) and the table has an `ota_0` and an `otadata` row. Other refusals:
/// [`Code::WrongChip`] (the board is not an ESP32-S3), [`Code::Empty`], [`Code::TooBig`] (longer
/// than the flash), [`Code::EspAppHeader`] (no app at `ota_0`, or a cut-off header),
/// [`Code::EspChipId`] and [`Code::EspSecureBoot`] (the app carries a secure-boot signature
/// block). The result does not depend on trailing bytes after the app (padding, so
/// a merged file of the flash size and a trimmed one give the same layout). Never panics.
///
/// The app extent ends where [`verify_image`] says the image ends (after the appended SHA-256),
/// so a secure-boot-signed app, whose signature sector follows the image, would be cut short and
/// fail to boot. EmberMesh's releases are not signed; an image that carries a signature block
/// (a secure-boot v2 block: `0xE7`, version 2 or 3, two zero bytes, at the image end or the next 4 KiB boundary) is refused rather than truncated.
pub fn esp_release_layout(board: &BoardSpec, merged: &[u8]) -> Result<EspReleaseLayout, Code> {
    if board.chip != Chip::Esp32s3 {
        return Err(Code::WrongChip);
    }
    if merged.is_empty() {
        return Err(Code::Empty);
    }
    if idx(board.flash_size).is_none_or(|flash| merged.len() > flash) {
        return Err(Code::TooBig);
    }
    if merged.first() != Some(&MAGIC) || merged.len() < HEADER_LEN {
        return Err(Code::EspAppHeader);
    }
    if le16(merged, CHIP_ID_AT) != Some(CHIP_ESP32S3) {
        return Err(Code::EspChipId);
    }
    let table = slice(merged, TABLE_ADDR, TABLE_LEN).ok_or(Code::EspTable)?;
    if esp_table_kind(board, table) != TableKind::Ours {
        return Err(Code::EspTable);
    }
    let rows = parse_table(table, board.flash_size).map_err(|_| Code::EspTable)?;
    let slot = rows
        .iter()
        .find(|r| r.ty == TYPE_APP && r.sub == SUB_OTA_0)
        .map(|r| r.region)
        .ok_or(Code::EspTable)?;
    let otadata = otadata_row(&rows)
        .filter(|o| OTADATA_AREA.contains(o))
        .ok_or(Code::EspTable)?;
    let boot = merged.get(..TABLE_ADDR).ok_or(Code::EspTable)?;
    verify_image(boot).map_err(|_| Code::EspImageCorrupt)?;
    let app = idx(slot.addr)
        .and_then(|at| merged.get(at..))
        .ok_or(Code::EspAppHeader)?;
    let is_app = app.first() == Some(&MAGIC)
        && le16(app, CHIP_ID_AT) == Some(CHIP_ESP32S3)
        && le32(app, APP_DESC_AT) == Some(APP_DESC_MAGIC);
    if !is_app {
        return Err(Code::EspAppHeader);
    }
    let in_slot = app
        .get(..app.len().min(idx(slot.len).unwrap_or(0)))
        .unwrap_or(&[]);
    let app_len = verify_image(in_slot).map_err(|_| Code::EspImageCorrupt)?;
    if has_signature_block(in_slot, app_len) {
        return Err(Code::EspSecureBoot);
    }
    let app_len = u32::try_from(app_len).map_err(|_| Code::EspImageCorrupt)?;
    Ok(EspReleaseLayout {
        boot: Region::new(0, ROWS_FROM),
        app_slot: slot,
        app_in_merged: Region::new(slot.addr, app_len),
        otadata,
    })
}

/// First byte of a secure-boot v2 signature block.
const SIG_BLOCK_MAGIC: u8 = 0xE7;
/// Secure-boot v2 signature blocks sit at the next 4 KiB boundary after the image.
const SIG_BLOCK_ALIGN: usize = 0x1000;

/// Whether the bytes after the image (it ends at `image_len` in `img`) start a secure-boot v2
/// signature block: the magic `0xE7`, a version of 2 or 3 and two zero bytes, either right at the
/// end of the image or at the next 4 KiB boundary, where the ESP-IDF signing tool puts it. Padding
/// of a merged file is `0xFF` or `0x00`, never this. Best effort: it recognises the v2 block,
/// which is what the ESP32-S3 uses.
fn has_signature_block(img: &[u8], image_len: usize) -> bool {
    [image_len, image_len.next_multiple_of(SIG_BLOCK_ALIGN)]
        .iter()
        .any(|at| {
            img.get(*at..at.saturating_add(4))
                .is_some_and(|b| matches!(b, [SIG_BLOCK_MAGIC, 2 | 3, 0, 0]))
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

/// Where the 32-byte project name sits in an app image: after the descriptor's magic, secure
/// version, two reserved words and the 32-byte version string.
const PROJECT_AT: usize = APP_DESC_AT + 0x30;
/// The length of the project name field.
const PROJECT_LEN: usize = 32;
/// How many bytes of an app's start [`esp_app_board`] needs: through the project name.
pub const ESP_APP_HEAD_LEN: usize = PROJECT_AT + PROJECT_LEN;
/// Project names of images built before the descriptor carried `embermesh-<alias>-`, with the
/// alias of the board they mark. A node flashed with one still counts as that board.
const LEGACY_MARKERS: &[(&str, &str)] = &[("lilygo-tdeck", "tdeck")];

/// What the app descriptor at the start of an ESP32-S3 app says about its board.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppBoard<'a> {
    /// No app descriptor: an empty or erased slot, or no ESP-IDF app, or too few bytes.
    None,
    /// An app with a descriptor whose project name carries no board marker (the images of
    /// boards without a [`BoardSpec::marker_prefix`], and anything that is not ours).
    Unmarked,
    /// An app marked for a board: the alias of the board (`tdeck`).
    Marked(&'a str),
}

/// Reads the app descriptor at the start of an app image or slot (`app_head`, the first
/// [`ESP_APP_HEAD_LEN`] bytes or more) and says which board marks it.
///
/// A name is marked when it starts with a board's [`BoardSpec::marker_prefix`] and has at least
/// one more byte (the role), or is a legacy marker. A name that only shares the start of a
/// prefix (`embermesh-tdeck`) is unmarked. A project name that is not UTF-8 is unmarked; one
/// without a NUL is read as its full 32 bytes. Never panics.
pub fn esp_app_board(app_head: &[u8]) -> AppBoard<'_> {
    let magic = app_head
        .get(APP_DESC_AT..APP_DESC_AT + 4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    if magic != Some(APP_DESC_MAGIC) {
        return AppBoard::None;
    }
    let Some(field) = app_head.get(PROJECT_AT..PROJECT_AT + PROJECT_LEN) else {
        return AppBoard::None;
    };
    let end = field.iter().position(|b| *b == 0).unwrap_or(field.len());
    let Ok(name) = core::str::from_utf8(&field[..end]) else {
        return AppBoard::Unmarked;
    };
    if let Some((_, alias)) = LEGACY_MARKERS.iter().find(|(n, _)| *n == name) {
        return AppBoard::Marked(alias);
    }
    for b in crate::BOARDS {
        if let Some(prefix) = b.marker_prefix
            && name.len() > prefix.len()
            && name.starts_with(prefix)
        {
            return AppBoard::Marked(b.alias);
        }
    }
    AppBoard::Unmarked
}

/// What the board gate says about flashing an image for a board onto a node of ours.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoardGate {
    /// Nothing more to check.
    Pass,
    /// The node runs an image of ours that is not marked for this board, which has a marker:
    /// go on only with a current backup of it, as for a foreign image.
    NeedsBackup,
}

/// The board gate for an image for `board` onto a node of ours (its partition table is ours)
/// whose active app reads as `node`.
///
/// - the node's app is marked for another board: refused;
/// - marked for `board`: pass;
/// - not marked (or no app) and `board` has a marker: needs a backup;
/// - not marked (or no app) and `board` has none: pass.
///
/// # Errors
///
/// [`Code::EspOtherBoard`] when the node's app is marked for a board other than `board`,
/// backup or not.
pub fn esp_board_gate(board: &BoardSpec, node: AppBoard<'_>) -> Result<BoardGate, Code> {
    match node {
        AppBoard::Marked(a) if a == board.alias || a == board.name => Ok(BoardGate::Pass),
        AppBoard::Marked(_) => Err(Code::EspOtherBoard),
        AppBoard::None | AppBoard::Unmarked if board.marker_prefix.is_some() => {
            Ok(BoardGate::NeedsBackup)
        }
        AppBoard::None | AppBoard::Unmarked => Ok(BoardGate::Pass),
    }
}

#[cfg(test)]
mod board_tests {
    use super::*;
    use crate::{BOARDS, board};

    fn head(name: &[u8]) -> Vec<u8> {
        let mut h = alloc::vec![0u8; ESP_APP_HEAD_LEN];
        h[APP_DESC_AT..APP_DESC_AT + 4].copy_from_slice(&APP_DESC_MAGIC.to_le_bytes());
        h[PROJECT_AT..PROJECT_AT + name.len()].copy_from_slice(name);
        h
    }

    fn spec(n: &str) -> &'static BoardSpec {
        board(n).expect("board in the table")
    }

    #[test]
    fn a_marker_names_its_board() {
        assert_eq!(
            esp_app_board(&head(b"embermesh-tdeck-companion")),
            AppBoard::Marked("tdeck")
        );
        assert_eq!(
            esp_app_board(&head(b"lilygo-tdeck")),
            AppBoard::Marked("tdeck")
        );
        // One byte of role is enough; the prefix alone is not.
        assert_eq!(
            esp_app_board(&head(b"embermesh-tdeck-x")),
            AppBoard::Marked("tdeck")
        );
        assert_eq!(
            esp_app_board(&head(b"embermesh-tdeck-")),
            AppBoard::Unmarked
        );
    }

    #[test]
    fn other_names_are_unmarked() {
        for n in [
            "embermesh-companion",
            "embermesh-repeater",
            "embermesh-bridge-espnow",
            "embermesh-tdeck",
            "embermesh-tdeckx-companion",
            "embermesh-xtdeck-companion",
            "Embermesh-tdeck-companion",
            "lilygo-tdeck2",
            "fw-esp",
            "",
        ] {
            assert_eq!(
                esp_app_board(&head(n.as_bytes())),
                AppBoard::Unmarked,
                "{n:?}"
            );
        }
    }

    #[test]
    fn a_bad_descriptor_is_none_or_unmarked_and_never_panics() {
        let full = head(b"embermesh-tdeck-companion");
        assert_eq!(esp_app_board(&[]), AppBoard::None);
        assert_eq!(esp_app_board(&[0xFF; ESP_APP_HEAD_LEN]), AppBoard::None);
        // Short: every length below the name's end is no app, none panics.
        for n in 0..ESP_APP_HEAD_LEN {
            assert_eq!(esp_app_board(&full[..n]), AppBoard::None, "{n}");
        }
        // Bad magic.
        let mut bad = full.clone();
        bad[APP_DESC_AT] ^= 1;
        assert_eq!(esp_app_board(&bad), AppBoard::None);
        // Not UTF-8, even behind a marker prefix.
        let mut raw = b"embermesh-tdeck-".to_vec();
        raw.push(0xFF);
        assert_eq!(esp_app_board(&head(&raw)), AppBoard::Unmarked);
        // No NUL: the full 32 bytes are the name.
        let mut h = head(b"embermesh-tdeck-");
        h[PROJECT_AT + 16..PROJECT_AT + 32].fill(b'a');
        assert_eq!(esp_app_board(&h), AppBoard::Marked("tdeck"));
        let mut h = head(b"x");
        h[PROJECT_AT..PROJECT_AT + 32].fill(b'a');
        assert_eq!(esp_app_board(&h), AppBoard::Unmarked);
        // Bytes after the NUL do not count.
        let mut h = head(b"embermesh-companion");
        h[PROJECT_AT + 20..PROJECT_AT + 24].copy_from_slice(b"tdec");
        assert_eq!(esp_app_board(&h), AppBoard::Unmarked);
    }

    #[test]
    fn every_marker_prefix_is_well_formed_and_unique() {
        let mut seen = alloc::vec::Vec::new();
        for b in BOARDS.iter().filter(|b| b.marker_prefix.is_some()) {
            let p = b.marker_prefix.unwrap_or_default();
            assert_eq!(b.chip, Chip::Esp32s3, "{}", b.name);
            assert!(p.len() + 1 < PROJECT_LEN, "{p}");
            assert_eq!(p, alloc::format!("embermesh-{}-", b.alias));
            assert!(!seen.contains(&p));
            seen.push(p);
        }
        assert_eq!(spec("tdeck").marker_prefix, Some("embermesh-tdeck-"));
        // The unmarked boards, and no prefix is the start of another.
        assert_eq!(spec("xiaos3").marker_prefix, None);
        assert_eq!(spec("rak3112").marker_prefix, None);
        for a in &seen {
            for b in &seen {
                assert!(a == b || !a.starts_with(b), "{a} {b}");
            }
        }
    }

    /// The boards that share their flash and partition table with another board refuse each
    /// other's images by the marker: the Station G2 against the 16 MB boards, the T-Beam Supreme
    /// against the Heltec V3.
    #[test]
    fn the_station_g2_and_the_supreme_are_told_apart_by_their_markers() {
        for (name, others) in [
            ("g2", &["rak3112", "tdeck", "tbeam1w", "hv4", "hv4r8"][..]),
            ("tbeams3", &["hv3", "xiaos3"][..]),
        ] {
            let b = spec(name);
            let project = alloc::format!("embermesh-{name}-repeater");
            let project = head(project.as_bytes());
            let node = esp_app_board(&project);
            assert_eq!(node, AppBoard::Marked(name));
            assert_eq!(esp_board_gate(b, node), Ok(BoardGate::Pass));
            for o in others {
                let o = spec(o);
                assert_eq!(
                    esp_board_gate(o, node),
                    Err(Code::EspOtherBoard),
                    "{name} node, {} image",
                    o.name
                );
                if o.marker_prefix.is_some() {
                    assert_eq!(
                        esp_board_gate(b, AppBoard::Marked(o.alias)),
                        Err(Code::EspOtherBoard),
                        "{} node, {name} image",
                        o.name
                    );
                }
            }
            // A node of ours without a marker needs a backup first.
            assert_eq!(
                esp_board_gate(b, AppBoard::Unmarked),
                Ok(BoardGate::NeedsBackup)
            );
        }
    }

    #[test]
    fn the_gate_follows_the_rules() {
        let (tdeck, rak, xiao) = (spec("tdeck"), spec("rak3112"), spec("xiaos3"));
        let marked = AppBoard::Marked("tdeck");
        // Marked for another board: refused, for every unmarked target and any other marker.
        assert_eq!(esp_board_gate(rak, marked), Err(Code::EspOtherBoard));
        assert_eq!(esp_board_gate(xiao, marked), Err(Code::EspOtherBoard));
        assert_eq!(
            esp_board_gate(tdeck, AppBoard::Marked("hv4r8")),
            Err(Code::EspOtherBoard)
        );
        assert_eq!(
            esp_board_gate(tdeck, AppBoard::Marked("")),
            Err(Code::EspOtherBoard)
        );
        // Marked for this board (by alias or name): pass.
        assert_eq!(esp_board_gate(tdeck, marked), Ok(BoardGate::Pass));
        assert_eq!(
            esp_board_gate(tdeck, AppBoard::Marked("lilygo-tdeck")),
            Ok(BoardGate::Pass)
        );
        // Unmarked or no app: a marked target needs a backup, an unmarked one passes.
        for n in [AppBoard::Unmarked, AppBoard::None] {
            assert_eq!(esp_board_gate(tdeck, n), Ok(BoardGate::NeedsBackup));
            assert_eq!(esp_board_gate(rak, n), Ok(BoardGate::Pass));
            assert_eq!(esp_board_gate(xiao, n), Ok(BoardGate::Pass));
        }
    }

    /// The XIAO ESP32-S3 and the Heltec V3 both have 8 MB of flash but different partition
    /// tables (the V3's windows are ZephCore's V3 map), so neither board's table is "ours" for the
    /// other. An image for one is still refused on a node of the other: by the board marker of
    /// a V3 image, and by the chip's PSRAM (octal on the XIAO, none on the V3) both ways.
    #[test]
    fn the_xiao_and_the_v3_refuse_each_other() {
        use crate::{EmbeddedPsram, PsramCheck, esp_psram_check};
        let (xiao, v3) = (spec("xiaos3"), spec("hv3"));
        let tab = |b: &BoardSpec| {
            let (bonds, lfs) = (b.data[0], b.data[1]);
            let mut t = alloc::vec::Vec::new();
            for (ty, sub, addr, len, label) in [
                (TYPE_DATA, SUB_OTADATA, 0xD000, 0x2000, "otadata"),
                (TYPE_APP, SUB_OTA_0, 0x1_0000, 0x1C_6000, "ota_0"),
                (TYPE_DATA, SUB_UNDEFINED, bonds.addr, bonds.len, "bonds"),
                (TYPE_DATA, SUB_LITTLEFS, lfs.addr, lfs.len, "lfs"),
            ] {
                let mut e = [0u8; 32];
                e[..2].copy_from_slice(&ENTRY_MAGIC);
                e[2] = ty;
                e[3] = sub;
                e[4..8].copy_from_slice(&addr.to_le_bytes());
                e[8..12].copy_from_slice(&len.to_le_bytes());
                e[12..12 + label.len()].copy_from_slice(label.as_bytes());
                t.extend_from_slice(&e);
            }
            t.resize(TABLE_LEN, 0xFF);
            t
        };
        let (xt, vt) = (tab(xiao), tab(v3));
        assert_eq!(esp_table_kind(xiao, &xt), TableKind::Ours);
        assert_eq!(esp_table_kind(v3, &vt), TableKind::Ours);
        assert!(matches!(esp_table_kind(xiao, &vt), TableKind::Foreign(_)));
        assert!(matches!(esp_table_kind(v3, &xt), TableKind::Foreign(_)));
        // A V3 image's marker refuses an image for the XIAO, backup or not.
        let hv3 = head(b"embermesh-hv3-repeater");
        assert_eq!(esp_app_board(&hv3), AppBoard::Marked("hv3"));
        assert_eq!(
            esp_board_gate(xiao, esp_app_board(&hv3)),
            Err(Code::EspOtherBoard)
        );
        // A XIAO image (unmarked) never passes as a V3's without a backup.
        let x = head(b"embermesh-repeater");
        assert_eq!(
            esp_board_gate(v3, esp_app_board(&x)),
            Ok(BoardGate::NeedsBackup)
        );
        // The chip's PSRAM refuses each board's image on the other's chip.
        assert!(matches!(
            esp_psram_check(xiao, Some(EmbeddedPsram::Absent)),
            PsramCheck::Contradiction { .. }
        ));
        assert!(matches!(
            esp_psram_check(v3, Some(EmbeddedPsram::Octal8M)),
            PsramCheck::Contradiction { .. }
        ));
    }

    #[test]
    fn the_new_code_is_a_refusal() {
        assert_eq!(Code::EspOtherBoard.as_str(), "E_ESP_OTHER_BOARD");
        assert!(Code::EspOtherBoard.is_refusal());
        assert!(Code::ALL.contains(&Code::EspOtherBoard));
    }
}
