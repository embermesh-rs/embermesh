//! Reading the program headers of a 32-bit little-endian ELF.

const PT_LOAD: u32 = 1;

fn u16_at(b: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(off..off + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(off..off + 4)?.try_into().ok()?))
}

/// Lowest and highest physical load address of the file-backed `PT_LOAD` segments, as
/// `(lo, hi)` with `hi` exclusive. `(0, 0)` when there are none.
pub fn load_range(elf: &[u8]) -> Result<(u32, u32), String> {
    if elf.get(..4) != Some(b"\x7fELF") {
        return Err("not an ELF file".into());
    }
    if elf.get(4) != Some(&1) || elf.get(5) != Some(&1) {
        return Err("not a 32-bit little-endian ELF".into());
    }
    let bad = || "truncated ELF program header table".to_string();
    let phoff = u32_at(elf, 0x1C).ok_or_else(bad)? as usize;
    let phentsize = usize::from(u16_at(elf, 0x2A).ok_or_else(bad)?);
    let phnum = usize::from(u16_at(elf, 0x2C).ok_or_else(bad)?);
    let (mut lo, mut hi) = (None::<u32>, 0u32);
    for n in 0..phnum {
        let ph = n
            .checked_mul(phentsize)
            .and_then(|o| o.checked_add(phoff))
            .ok_or_else(bad)?;
        let p_type = u32_at(elf, ph).ok_or_else(bad)?;
        let paddr = u32_at(elf, ph + 12).ok_or_else(bad)?;
        let filesz = u32_at(elf, ph + 16).ok_or_else(bad)?;
        if p_type != PT_LOAD || filesz == 0 {
            continue;
        }
        let end = paddr
            .checked_add(filesz)
            .ok_or("segment end overflows 32 bits")?;
        lo = Some(lo.map_or(paddr, |l| l.min(paddr)));
        hi = hi.max(end);
    }
    Ok((lo.unwrap_or(0), hi))
}

/// Address of `name` in `llvm-nm` output.
pub fn nm_symbol(nm_output: &str, name: &str) -> Option<u32> {
    nm_output.lines().find_map(|l| {
        let mut f = l.split_whitespace();
        let (addr, _kind, sym) = (f.next()?, f.next()?, f.next()?);
        (sym == name).then(|| u32::from_str_radix(addr, 16).ok())?
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An ELF32 header plus program headers `(type, paddr, filesz)`.
    fn elf(phdrs: &[(u32, u32, u32)]) -> Vec<u8> {
        let mut b = vec![0u8; 52];
        b[..4].copy_from_slice(b"\x7fELF");
        b[4] = 1;
        b[5] = 1;
        b[0x1C..0x20].copy_from_slice(&52u32.to_le_bytes());
        b[0x2A..0x2C].copy_from_slice(&32u16.to_le_bytes());
        b[0x2C..0x2E].copy_from_slice(&(phdrs.len() as u16).to_le_bytes());
        for &(t, pa, fs) in phdrs {
            let mut ph = [0u8; 32];
            ph[0..4].copy_from_slice(&t.to_le_bytes());
            ph[12..16].copy_from_slice(&pa.to_le_bytes());
            ph[16..20].copy_from_slice(&fs.to_le_bytes());
            b.extend_from_slice(&ph);
        }
        b
    }

    #[test]
    fn range_spans_the_file_backed_loads() {
        let e = elf(&[
            (1, 0x27000, 0x100),
            (1, 0x30000, 0x40),
            (1, 0x20000008, 0),
            (6, 0, 9),
        ]);
        assert_eq!(load_range(&e), Ok((0x27000, 0x30040)));
    }

    #[test]
    fn no_loads_gives_zero() {
        assert_eq!(load_range(&elf(&[(6, 0x100, 8)])), Ok((0, 0)));
    }

    #[test]
    fn rejects_bad_files() {
        assert!(load_range(b"").is_err());
        assert!(load_range(b"\x7fELF\x02\x01").is_err());
        let mut e = elf(&[(1, 0, 1)]);
        e.truncate(60);
        assert!(load_range(&e).is_err());
        assert!(load_range(&elf(&[(1, u32::MAX, 2)])).is_err());
    }

    #[test]
    fn finds_symbols() {
        let nm = "20000008 B foo\n20001000 b __euninit\n2003a000 A _stack_end\n";
        assert_eq!(nm_symbol(nm, "__euninit"), Some(0x2000_1000));
        assert_eq!(nm_symbol(nm, "_stack_end"), Some(0x2003_A000));
        assert_eq!(nm_symbol(nm, "missing"), None);
    }
}
