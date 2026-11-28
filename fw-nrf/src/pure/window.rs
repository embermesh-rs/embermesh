//! A window of the internal flash: the range and alignment rules every region applies before it
//! touches the bridge, so a region can never reach another.

use em_app::storage::FlashFault;

/// Flash page (erase) size.
pub const PAGE: u32 = 4096;

/// A region of the internal flash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    /// First byte.
    pub start: u32,
    /// Length in bytes.
    pub len: u32,
    /// Program granularity in bytes (nRF52 flash words: 4; nRF54L RRAM lines: 16): the alignment
    /// of every write's address and length.
    pub prog: u32,
}

impl Window {
    /// The absolute address of `off`, if `off..off + len` lies inside the window.
    ///
    /// # Errors
    ///
    /// [`FlashFault::OutOfRange`] if the range leaves the window.
    pub fn addr(&self, off: u32, len: usize) -> Result<u32, FlashFault> {
        let end = u64::from(off) + len as u64;
        if end > u64::from(self.len) {
            return Err(FlashFault::OutOfRange);
        }
        Ok(self.start + off)
    }

    /// The absolute address for a read.
    ///
    /// # Errors
    ///
    /// [`FlashFault::OutOfRange`] if the range leaves the window.
    pub fn read_addr(&self, off: u32, len: usize) -> Result<u32, FlashFault> {
        self.addr(off, len)
    }

    /// The absolute address for a program of `len` bytes; both must be aligned to `prog`.
    ///
    /// # Errors
    ///
    /// [`FlashFault::OutOfRange`] or [`FlashFault::Misaligned`].
    pub fn write_addr(&self, off: u32, len: usize) -> Result<u32, FlashFault> {
        let a = self.addr(off, len)?;
        if !a.is_multiple_of(self.prog) || !len.is_multiple_of(self.prog as usize) {
            return Err(FlashFault::Misaligned);
        }
        Ok(a)
    }

    /// The absolute address for an erase of `len` bytes; both must be page aligned.
    ///
    /// # Errors
    ///
    /// [`FlashFault::OutOfRange`] or [`FlashFault::Misaligned`].
    pub fn erase_addr(&self, off: u32, len: u32) -> Result<u32, FlashFault> {
        let a = self.addr(off, len as usize)?;
        if !a.is_multiple_of(PAGE) || !len.is_multiple_of(PAGE) {
            return Err(FlashFault::Misaligned);
        }
        Ok(a)
    }
}

#[cfg(all(test, not(target_os = "none")))]
mod tests {
    use super::*;

    const LFS: Window = Window {
        start: 0xD4000,
        len: 0x2_0000,
        prog: 4,
    };
    const BONDS: Window = Window {
        start: 0xD0000,
        len: 0x4000,
        prog: 4,
    };
    /// An RRAM-style window: 16-byte program lines.
    const RRAM: Window = Window {
        start: 0x14E000,
        len: 0x1_7000,
        prog: 16,
    };

    #[test]
    fn refuses_anything_outside() {
        assert_eq!(LFS.addr(0, 16), Ok(0xD4000));
        assert_eq!(LFS.addr(0x2_0000 - 16, 16), Ok(0xF4000 - 16));
        assert_eq!(LFS.addr(0x2_0000 - 15, 16), Err(FlashFault::OutOfRange));
        assert_eq!(LFS.addr(u32::MAX, 16), Err(FlashFault::OutOfRange));
        assert_eq!(LFS.addr(0x2_0000, 0), Ok(0xF4000));
        assert_eq!(BONDS.addr(0x4000, 1), Err(FlashFault::OutOfRange));
    }

    #[test]
    fn writes_need_word_alignment() {
        assert_eq!(BONDS.write_addr(0, 4), Ok(0xD0000));
        assert_eq!(BONDS.write_addr(4, 1020), Ok(0xD0004));
        assert_eq!(BONDS.write_addr(2, 4), Err(FlashFault::Misaligned));
        assert_eq!(BONDS.write_addr(0, 6), Err(FlashFault::Misaligned));
        assert_eq!(BONDS.write_addr(0x4000, 4), Err(FlashFault::OutOfRange));
    }

    #[test]
    fn the_program_granularity_is_per_window() {
        assert_eq!(RRAM.write_addr(0, 16), Ok(0x14E000));
        assert_eq!(RRAM.write_addr(16, 32), Ok(0x14E010));
        // Word aligned is not enough on a 16-byte line.
        assert_eq!(RRAM.write_addr(4, 16), Err(FlashFault::Misaligned));
        assert_eq!(RRAM.write_addr(0, 20), Err(FlashFault::Misaligned));
        assert_eq!(RRAM.write_addr(0, 4), Err(FlashFault::Misaligned));
        // The same offsets pass on the 4-byte windows.
        assert_eq!(BONDS.write_addr(4, 16), Ok(0xD0004));
        assert_eq!(BONDS.write_addr(0, 20), Ok(0xD0000));
        // Range checks still come first.
        assert_eq!(RRAM.write_addr(0x1_7000, 16), Err(FlashFault::OutOfRange));
        // Erases follow the page, not the program size.
        assert_eq!(RRAM.erase_addr(0x1000, 0x2000), Ok(0x14F000));
    }

    #[test]
    fn erases_need_page_alignment() {
        assert_eq!(BONDS.erase_addr(0, 0x4000), Ok(0xD0000));
        assert_eq!(BONDS.erase_addr(0x1000, 0x1000), Ok(0xD1000));
        assert_eq!(BONDS.erase_addr(0x800, 0x1000), Err(FlashFault::Misaligned));
        assert_eq!(BONDS.erase_addr(0, 0x800), Err(FlashFault::Misaligned));
        assert_eq!(
            BONDS.erase_addr(0x3000, 0x2000),
            Err(FlashFault::OutOfRange)
        );
    }

    #[test]
    fn the_regions_tile_the_space_below_the_bootloader() {
        assert_eq!(BONDS.start + BONDS.len, LFS.start);
        assert_eq!(LFS.start + LFS.len, 0xF4000);
    }
}
