//! ELF files for the nRF54L15: 32-bit little-endian ARM, whose `PT_LOAD` segments with file data
//! are written at their physical addresses.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::bytes::{idx, le16, le32, merge, slice};
use crate::{Code, MAX_SPANS, Region};

const EHDR_LEN: usize = 52;
const PHDR_LEN: u16 = 32;
const CLASS_32: u8 = 1;
const DATA_LE: u8 = 1;
const EM_ARM: u16 = 40;
const PT_LOAD: u32 = 1;
/// `e_phnum` value that moves the real count elsewhere; never used by firmware images.
const PN_XNUM: u16 = 0xFFFF;

/// The merged, sorted spans the loadable segments write, or the refusal.
pub(crate) fn spans(image: &[u8]) -> Result<Vec<Region>, (Code, String)> {
    let bad = |d: String| Err((Code::ElfMalformed, d));
    if image.len() < EHDR_LEN {
        return bad(format!("{} bytes, shorter than an ELF header", image.len()));
    }
    let (class, data) = (image.get(4).copied(), image.get(5).copied());
    if (class, data) != (Some(CLASS_32), Some(DATA_LE)) {
        return bad("not a 32-bit little-endian ELF".into());
    }
    let machine = le16(image, 18).unwrap_or(0);
    if machine != EM_ARM {
        return Err((
            Code::WrongChip,
            format!("ELF machine {machine}, the nRF54L15 needs ARM ({EM_ARM})"),
        ));
    }
    let (Some(phoff), Some(phentsize), Some(phnum)) =
        (le32(image, 28), le16(image, 42), le16(image, 44))
    else {
        return bad("the ELF header is cut off".into());
    };
    if phnum == PN_XNUM || (phnum > 0 && phentsize != PHDR_LEN) {
        return bad(format!(
            "{phnum} program headers of {phentsize} bytes, want {PHDR_LEN}"
        ));
    }
    let mut spans = Vec::new();
    for i in 0..phnum {
        let ph = idx(phoff)
            .and_then(|o| o.checked_add(usize::from(i) * usize::from(PHDR_LEN)))
            .and_then(|o| slice(image, o, usize::from(PHDR_LEN)));
        let Some(ph) = ph else {
            return bad(format!("program header {i} is outside the file"));
        };
        let field = |at: usize| le32(ph, at).unwrap_or(0);
        let (ty, offset, paddr, filesz) = (field(0), field(4), field(12), field(16));
        if ty != PT_LOAD || filesz == 0 {
            continue;
        }
        let in_file = idx(offset).and_then(|o| slice(image, o, idx(filesz)?));
        if in_file.is_none() {
            return bad(format!(
                "segment {i}: {filesz:#x} bytes at file offset {offset:#x} reach past the end"
            ));
        }
        let r = Region::new(paddr, filesz);
        if r.end() > u64::from(u32::MAX) + 1 {
            return bad(format!("segment {i} at {r} runs past 4 GiB"));
        }
        // Unreachable today (`e_phnum` is below 0xFFFF), kept so the bound holds by itself.
        if spans.len() >= MAX_SPANS {
            return bad(format!("more than {MAX_SPANS} loadable segments"));
        }
        spans.push(r);
    }
    if spans.is_empty() {
        return bad("no PT_LOAD segment with file data".into());
    }
    merge(spans).map_err(|(a, b)| (Code::ElfMalformed, format!("segments {a} and {b} overlap")))
}
