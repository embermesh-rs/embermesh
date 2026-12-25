//! A limit on the blocks that one call of the store reads and writes, and on its time.

use alloc::rc::Rc;
use core::cell::Cell;
use core::fmt;

use embedded_sdmmc::{Block, BlockCount, BlockDevice, BlockIdx};

/// A card that can tell the time, for the time limit of [`SdStore::open`](crate::SdStore::open).
pub trait Clock {
    /// A monotonic clock in microseconds (any origin).
    fn now_us(&self) -> u64;
}

#[derive(Clone, Copy)]
struct Limit {
    /// Blocks that may still go through.
    blocks: u32,
    /// When the time is over.
    until_us: u64,
}

/// What is left of the limit. Shared, so that it can be asked when the card is gone.
#[derive(Clone)]
pub(crate) struct Meter(Rc<Cell<Option<Limit>>>);

impl Meter {
    /// No limit.
    pub(crate) fn new() -> Self {
        Self(Rc::new(Cell::new(None)))
    }

    /// No limit from here on.
    pub(crate) fn lift(&self) {
        self.0.set(None);
    }

    /// Whether the limit has stopped an access, or would stop the next one.
    pub(crate) fn is_spent(&self) -> bool {
        self.0.get().is_some_and(|l| l.blocks == 0)
    }

    fn spend(&self) {
        self.0.set(self.0.get().map(|l| Limit { blocks: 0, ..l }));
    }
}

/// A card with a [`Meter`].
pub(crate) struct Metered<D> {
    pub(crate) dev: D,
    pub(crate) meter: Meter,
    now_us: fn(&D) -> u64,
}

impl<D> Metered<D> {
    /// `dev` without a limit.
    pub(crate) fn new(dev: D) -> Self
    where
        D: Clock,
    {
        Self {
            dev,
            meter: Meter::new(),
            now_us: D::now_us,
        }
    }

    /// Lets `blocks` more blocks through in the next `us` microseconds. After that every access
    /// fails.
    pub(crate) fn limit(&self, blocks: u32, us: u64) {
        self.meter.0.set(Some(Limit {
            blocks,
            until_us: (self.now_us)(&self.dev).saturating_add(us),
        }));
    }

    /// Whether `blocks` more blocks would go through, if they took `us` microseconds.
    pub(crate) fn allows(&self, blocks: u32, us: u64) -> bool {
        self.meter.0.get().is_none_or(|l| {
            l.blocks > blocks && (self.now_us)(&self.dev).saturating_add(us) < l.until_us
        })
    }

    /// Before the first of some writes that belong together: whether `blocks` and `us` are left for
    /// them. If not, the limit is spent.
    pub(crate) fn begin_writes(&self, blocks: u32, us: u64) -> bool {
        let ok = self.allows(blocks, us);
        if !ok {
            self.meter.spend();
        }
        ok
    }

    fn take(&self, blocks: usize) -> bool {
        let Some(l) = self.meter.0.get() else {
            return true;
        };
        let left = u32::try_from(blocks)
            .ok()
            .and_then(|n| l.blocks.checked_sub(n))
            .filter(|_| (self.now_us)(&self.dev) < l.until_us);
        self.meter.0.set(Some(Limit {
            blocks: left.unwrap_or(0),
            ..l
        }));
        left.is_some()
    }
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
            Self::Spent => f.write_str("too much work for one call"),
        }
    }
}

impl<E: core::error::Error> core::error::Error for MeterError<E> {}

impl<D: BlockDevice> BlockDevice for Metered<D> {
    type Error = MeterError<D::Error>;

    fn read(&self, blocks: &mut [Block], start: BlockIdx) -> Result<(), Self::Error> {
        if !self.take(blocks.len()) {
            return Err(MeterError::Spent);
        }
        self.dev.read(blocks, start).map_err(MeterError::Card)
    }

    fn write(&self, blocks: &[Block], start: BlockIdx) -> Result<(), Self::Error> {
        if !self.take(blocks.len()) {
            return Err(MeterError::Spent);
        }
        self.dev.write(blocks, start).map_err(MeterError::Card)
    }

    fn num_blocks(&self) -> Result<BlockCount, Self::Error> {
        self.dev.num_blocks().map_err(MeterError::Card)
    }
}
