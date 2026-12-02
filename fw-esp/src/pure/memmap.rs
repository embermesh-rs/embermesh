//! Where in the ESP32-S3 address map a buffer lives.

/// The ESP32-S3's internal SRAM on the data bus (SRAM1 and SRAM2; the reclaimed bootloader RAM
/// and every thread stack are inside it).
pub const INTERNAL_DRAM: core::ops::Range<usize> = 0x3FC8_8000..0x3FD0_0000;
/// The cache-mapped window of the data bus: external flash (read-only data) and PSRAM. None of
/// it can be read while a flash erase or write has the cache off.
pub const CACHE_MAPPED_DATA: core::ops::Range<usize> = 0x3C00_0000..0x3E00_0000;

/// Whether `addr` lies in internal SRAM, where a buffer stays readable while the flash is busy.
pub const fn is_internal_dram(addr: usize) -> bool {
    addr >= INTERNAL_DRAM.start && addr < INTERNAL_DRAM.end
}

/// Whether `addr` is behind the cache (flash data or PSRAM).
pub const fn is_cache_mapped(addr: usize) -> bool {
    addr >= CACHE_MAPPED_DATA.start && addr < CACHE_MAPPED_DATA.end
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_map() {
        assert!(is_internal_dram(0x3FC8_8000));
        assert!(is_internal_dram(0x3FCF_FFFF));
        assert!(!is_internal_dram(0x3FD0_0000));
        assert!(!is_internal_dram(0x3FC8_7FFF));
        assert!(!is_internal_dram(0x3C00_0000));
        assert!(is_cache_mapped(0x3C00_0000));
        assert!(is_cache_mapped(0x3DFF_FFFF));
        assert!(!is_cache_mapped(0x3E00_0000));
        assert!(!is_cache_mapped(0x3FC9_0000));
        assert!(!is_cache_mapped(0));
        assert!(!is_internal_dram(usize::MAX));
    }
}
