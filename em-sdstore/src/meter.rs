//! A limit on the blocks that one call of the store reads and writes.

use alloc::rc::Rc;
use core::cell::Cell;
use core::fmt;

use embedded_sdmmc::{Block, BlockCount, BlockDevice, BlockIdx};

/// What is left of the limit. Shared, so that it can be asked when the card is gone.
#[derive(Clone)]
pub(crate) struct Meter(Rc<Cell<Option<u32>>>);

impl Meter {
    /// Lets `blocks` more blocks through; after them every access fails.
    pub(crate) fn new(blocks: u32) -> Self {
        Self(Rc::new(Cell::new(Some(blocks))))
    }

    /// Starts over with `blocks`.
    pub(crate) fn limit(&self, blocks: u32) {
        self.0.set(Some(blocks));
    }

    /// No limit from here on.
    pub(crate) fn lift(&self) {
        self.0.set(None);
    }

    /// Whether `blocks` more blocks would go through.
    pub(crate) fn allows(&self, blocks: u32) -> bool {
        self.0.get().is_none_or(|left| left > blocks)
    }

    /// Whether the limit has stopped an access, or would stop the next one.
    pub(crate) fn is_spent(&self) -> bool {
        self.0.get() == Some(0)
    }

    fn take(&self, blocks: usize) -> bool {
        let Some(left) = self.0.get() else {
            return true;
        };
        let after = u32::try_from(blocks).ok().and_then(|n| left.checked_sub(n));
        self.0.set(Some(after.unwrap_or(0)));
        after.is_some()
    }
}

/// A card with a [`Meter`].
pub(crate) struct Metered<D> {
    pub(crate) dev: D,
    pub(crate) meter: Meter,
}

/// Why an access to a [`Metered`] card failed.
#[derive(Debug)]
pub(crate) enum MeterError<E> {
    /// The card's own error.
    Card(E),
    /// The limit is used up.
    Spent,
}

impl<E: fmt::Display> fmt::Display for MeterError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Card(e) => e.fmt(f),
            Self::Spent => f.write_str("too many blocks for one call"),
        }
    }
}

impl<E: core::error::Error> core::error::Error for MeterError<E> {}

impl<D: BlockDevice> BlockDevice for Metered<D> {
    type Error = MeterError<D::Error>;

    fn read(&self, blocks: &mut [Block], start: BlockIdx) -> Result<(), Self::Error> {
        if !self.meter.take(blocks.len()) {
            return Err(MeterError::Spent);
        }
        self.dev.read(blocks, start).map_err(MeterError::Card)
    }

    fn write(&self, blocks: &[Block], start: BlockIdx) -> Result<(), Self::Error> {
        if !self.meter.take(blocks.len()) {
            return Err(MeterError::Spent);
        }
        self.dev.write(blocks, start).map_err(MeterError::Card)
    }

    fn num_blocks(&self) -> Result<BlockCount, Self::Error> {
        self.dev.num_blocks().map_err(MeterError::Card)
    }
}
