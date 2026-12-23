//! The raw flash seen by the littlefs volumes and the bond store.

/// Why a raw flash call failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlashFault {
    /// The flash driver reported an error.
    Failed,
    /// The operation did not finish in time.
    Timeout,
    /// The range lies outside the region.
    OutOfRange,
    /// The offset or length is not aligned as the operation needs.
    Misaligned,
    /// Writes are refused (read-only probe mount).
    ReadOnly,
}

/// A flash region with blocking operations. Offsets are relative to the region start; the
/// implementation range-checks them, so a region can never reach another.
pub trait BlockDevice {
    /// Erase block size in bytes.
    const BLOCK_SIZE: usize;
    /// Number of erase blocks.
    const BLOCK_COUNT: usize;
    /// Read granularity in bytes.
    const READ_SIZE: usize;
    /// Program granularity in bytes.
    const PROG_SIZE: usize;

    /// Puts the device into its lowest-power state before the node halts (QSPI deep
    /// power-down). The device is not used afterwards. Default: nothing.
    fn power_down(&mut self) {}

    /// Reads `buf.len()` bytes at `off`.
    ///
    /// # Errors
    ///
    /// [`FlashFault`] on a device error or a range error.
    fn read(&mut self, off: u32, buf: &mut [u8]) -> Result<(), FlashFault>;

    /// Programs `data` at `off`.
    ///
    /// # Errors
    ///
    /// [`FlashFault`] on a device error, a range error or a refused write.
    fn write(&mut self, off: u32, data: &[u8]) -> Result<(), FlashFault>;

    /// Erases `len` bytes at `off`, both block aligned.
    ///
    /// # Errors
    ///
    /// [`FlashFault`] on a device error, a range error or misalignment.
    fn erase(&mut self, off: u32, len: u32) -> Result<(), FlashFault>;
}

/// Bytes per block of a [`RamBlockDevice`].
pub const RAM_BLOCK_SIZE: usize = 4096;

/// A RAM flash image for host tests: `N` bytes (a multiple of 4096), erased to 0xFF.
///
/// It behaves like NOR flash: a write can only clear bits, writes must be aligned to
/// [`BlockDevice::PROG_SIZE`], erases to the block size, and every range is checked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RamBlockDevice<const N: usize> {
    data: [u8; N],
    /// Writes accepted so far.
    pub writes: u32,
    /// Erases accepted so far.
    pub erases: u32,
    /// Fail every `write`/`erase` with [`FlashFault::Failed`] once this many more have been
    /// accepted (`Some(0)` fails the next one); `None` never fails.
    pub fail_after: Option<u32>,
    /// The first `write` or `erase` that [`Self::fail_after`] fails still does the first half of
    /// its work, like a power cut in the middle of it.
    pub tear: bool,
    /// Fail every `read` with [`FlashFault::Failed`] while set.
    pub fail_reads: bool,
}

impl<const N: usize> RamBlockDevice<N> {
    /// An erased image.
    pub const fn new() -> Self {
        assert!(
            N.is_multiple_of(RAM_BLOCK_SIZE),
            "N must be a multiple of the block size"
        );
        Self {
            data: [0xFF; N],
            writes: 0,
            erases: 0,
            fail_after: None,
            tear: false,
            fail_reads: false,
        }
    }

    /// The image.
    pub fn as_slice(&self) -> &[u8] {
        &self.data
    }

    /// The image, mutable (test setup: plant garbage without counting a write).
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.data
    }

    fn span(off: u32, len: usize) -> Result<core::ops::Range<usize>, FlashFault> {
        let start = usize::try_from(off).map_err(|_| FlashFault::OutOfRange)?;
        let end = start.checked_add(len).ok_or(FlashFault::OutOfRange)?;
        if end > N {
            return Err(FlashFault::OutOfRange);
        }
        Ok(start..end)
    }

    /// How many of `len` bytes the next operation gets to, and what it returns.
    fn check_fail(&mut self, len: usize) -> (usize, Result<(), FlashFault>) {
        match &mut self.fail_after {
            Some(0) => {
                let torn = core::mem::take(&mut self.tear);
                (if torn { len / 2 } else { 0 }, Err(FlashFault::Failed))
            }
            Some(n) => {
                *n -= 1;
                (len, Ok(()))
            }
            None => (len, Ok(())),
        }
    }
}

impl<const N: usize> Default for RamBlockDevice<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> BlockDevice for RamBlockDevice<N> {
    const BLOCK_SIZE: usize = RAM_BLOCK_SIZE;
    const BLOCK_COUNT: usize = N / RAM_BLOCK_SIZE;
    const READ_SIZE: usize = 16;
    const PROG_SIZE: usize = 16;

    fn read(&mut self, off: u32, buf: &mut [u8]) -> Result<(), FlashFault> {
        if self.fail_reads {
            return Err(FlashFault::Failed);
        }
        let r = Self::span(off, buf.len())?;
        buf.copy_from_slice(&self.data[r]);
        Ok(())
    }

    fn write(&mut self, off: u32, data: &[u8]) -> Result<(), FlashFault> {
        let r = Self::span(off, data.len())?;
        if !r.start.is_multiple_of(Self::PROG_SIZE) || !data.len().is_multiple_of(Self::PROG_SIZE) {
            return Err(FlashFault::Misaligned);
        }
        let (done, end) = self.check_fail(data.len());
        self.writes += u32::from(end.is_ok());
        // NOR flash: programming can only clear bits.
        for (d, s) in self.data[r].iter_mut().zip(&data[..done]) {
            *d &= *s;
        }
        end
    }

    fn erase(&mut self, off: u32, len: u32) -> Result<(), FlashFault> {
        let r = Self::span(
            off,
            usize::try_from(len).map_err(|_| FlashFault::OutOfRange)?,
        )?;
        if !r.start.is_multiple_of(Self::BLOCK_SIZE) || !r.len().is_multiple_of(Self::BLOCK_SIZE) {
            return Err(FlashFault::Misaligned);
        }
        let (done, end) = self.check_fail(r.len());
        self.erases += u32::from(end.is_ok());
        self.data[r][..done].fill(0xFF);
        end
    }
}

/// The device type of a store without an external flash (`LfsStore<I, NoExt>`). It cannot be
/// constructed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoExt {}

impl BlockDevice for NoExt {
    const BLOCK_SIZE: usize = 4096;
    const BLOCK_COUNT: usize = 0;
    const READ_SIZE: usize = 16;
    const PROG_SIZE: usize = 16;

    fn read(&mut self, _off: u32, _buf: &mut [u8]) -> Result<(), FlashFault> {
        match *self {}
    }

    fn write(&mut self, _off: u32, _data: &[u8]) -> Result<(), FlashFault> {
        match *self {}
    }

    fn erase(&mut self, _off: u32, _len: u32) -> Result<(), FlashFault> {
        match *self {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Dev = RamBlockDevice<8192>;

    #[test]
    fn starts_erased_and_reads_back() {
        let mut d = Dev::new();
        let mut b = [0u8; 32];
        d.read(4090, &mut b[..6]).unwrap();
        assert_eq!(&b[..6], &[0xFF; 6]);
        assert_eq!(Dev::BLOCK_COUNT, 2);
    }

    #[test]
    fn write_clears_bits_only_and_erase_restores() {
        let mut d = Dev::new();
        d.write(16, &[0xF0; 16]).unwrap();
        d.write(16, &[0x3C; 16]).unwrap();
        let mut b = [0u8; 16];
        d.read(16, &mut b).unwrap();
        assert_eq!(b, [0x30; 16]);
        d.erase(0, 4096).unwrap();
        d.read(16, &mut b).unwrap();
        assert_eq!(b, [0xFF; 16]);
        assert_eq!((d.writes, d.erases), (2, 1));
    }

    #[test]
    fn range_and_alignment_are_checked() {
        let mut d = Dev::new();
        let mut b = [0u8; 16];
        assert_eq!(d.read(8192, &mut b), Err(FlashFault::OutOfRange));
        assert_eq!(d.read(8185, &mut b), Err(FlashFault::OutOfRange));
        assert_eq!(d.read(u32::MAX, &mut b), Err(FlashFault::OutOfRange));
        assert_eq!(d.write(8, &[0; 16]), Err(FlashFault::Misaligned));
        assert_eq!(d.write(0, &[0; 8]), Err(FlashFault::Misaligned));
        assert_eq!(d.write(8192, &[0; 16]), Err(FlashFault::OutOfRange));
        assert_eq!(d.erase(100, 4096), Err(FlashFault::Misaligned));
        assert_eq!(d.erase(0, 100), Err(FlashFault::Misaligned));
        assert_eq!(d.erase(4096, 8192), Err(FlashFault::OutOfRange));
        assert_eq!((d.writes, d.erases), (0, 0));
        assert!(d.as_slice().iter().all(|&x| x == 0xFF));
    }

    #[test]
    fn fail_after_counts_down() {
        let mut d = Dev::new();
        d.fail_after = Some(1);
        d.write(0, &[0; 16]).unwrap();
        assert_eq!(d.write(16, &[0; 16]), Err(FlashFault::Failed));
        assert_eq!(d.erase(0, 4096), Err(FlashFault::Failed));
        let mut b = [0u8; 16];
        d.read(0, &mut b).unwrap();
    }

    #[test]
    fn a_torn_operation_does_half_of_its_work_once() {
        let mut d = Dev::new();
        d.write(4096, &[0; 32]).unwrap();
        d.fail_after = Some(0);
        d.tear = true;
        assert_eq!(d.write(0, &[0; 32]), Err(FlashFault::Failed));
        assert_eq!(d.write(32, &[0; 32]), Err(FlashFault::Failed));
        assert_eq!(d.as_slice()[..16], [0; 16]);
        assert!(d.as_slice()[16..4096].iter().all(|&x| x == 0xFF));
        d.tear = true;
        assert_eq!(d.erase(0, 8192), Err(FlashFault::Failed));
        assert_eq!(d.as_slice()[..16], [0xFF; 16]);
        assert_eq!(d.as_slice()[4096..4128], [0; 32]);
        assert_eq!((d.writes, d.erases), (1, 0));
    }
}
