//! The microSD card over SPI, as an [`embedded_sdmmc::BlockDevice`] ([`SdCard`]).
//!
//! The driver speaks the SD card's SPI protocol (CMD0, CMD8, ACMD41, CMD58, CMD16, CMD59, the
//! CSD and CID, single-block CMD17 reads and CMD24 writes, CMD13 after each write) over an
//! [`SdLink`]: the platform's access to a bus the card may share with other devices. The link
//! gives the driver short *sessions* (bus taken, card selected); the driver keeps each session
//! to one command, or one command and one data block, and never holds one while the card is
//! busy programming a written block. That keeps the bus free for the other devices.
//!
//! Protocol details:
//!
//! - Every command carries its CRC7. After start-up the driver turns the card's CRC checking on
//!   (CMD59), so the card also checks the CRC16 the driver sends with each written block. A card
//!   that refuses CMD59 runs without it.
//! - Read blocks are checked against their CRC16. A block (read or write) is tried again once
//!   after a CRC error or an error token; a second failure is returned.
//! - SDHC/SDXC cards take block addresses, SDSC cards byte addresses (block length set to 512).
//! - Single-block transfers only: a multi-block request is a loop of single blocks.
//!
//! Time limits (from [`SdLink::now_us`] and [`SdIo::now_us`]): start-up [`INIT_TIMEOUT_US`],
//! the data token of a read [`TOKEN_TIMEOUT_US`] (with the bus held: the card normally answers
//! in well under a millisecond), a write's busy time [`WRITE_BUSY_TIMEOUT_MS`] (with the bus
//! released between polls, [`BUSY_POLL_US`] apart). Every wait also has a loop bound derived
//! from those limits, so a clock that stops cannot hang the driver.
//!
//! The card is untrusted input: any byte sequence it sends ends in an `Ok` or a [`CardError`],
//! never a panic or an endless loop.
//!
//! The busy wait after a write blocks the caller: [`BlockDevice`] (and so embedded-sdmmc) is
//! synchronous, so the driver cannot hand control back while the card programs. The bus is
//! released between polls, so the other devices on it (the T-Deck's radio and display) are not
//! held up, but the calling task is: on the T-Deck that is the storage task, which runs on the
//! main executor beside the UI and the mesh loop, while the radio's interrupt executor still
//! preempts it. A typical card programs a block in well under a millisecond and a slow one in a
//! few; the worst case is [`WRITE_BUSY_TIMEOUT_MS`], after which the write fails with
//! [`CardError::Timeout`] and the next command first waits out the busy time again. Failing
//! early (for example after 50 ms) and retrying after an async timer was considered: it would
//! need an asynchronous block device through embedded-sdmmc, or a write that can stop half way
//! through a file update, and a card that is that slow stalls the store either way.

use core::cell::{Cell, RefCell};
use core::fmt;

use embedded_sdmmc::{Block, BlockCount, BlockDevice, BlockIdx};

/// How long [`SdCard::init`] may take, microseconds.
pub const INIT_TIMEOUT_US: u64 = 1_000_000;
/// How long a read waits for the card's data token, holding the bus, microseconds.
pub const TOKEN_TIMEOUT_US: u64 = 100_000;
/// How long a write waits for the card to finish programming, milliseconds.
pub const WRITE_BUSY_TIMEOUT_MS: u32 = 500;
/// The pause between two busy polls (the bus is released meanwhile), microseconds.
pub const BUSY_POLL_US: u32 = 100;
/// The pause between two ACMD41 polls during start-up, microseconds.
const ACMD41_POLL_US: u32 = 5_000;
/// CMD0 tries in [`SdCard::wake`].
const WAKE_TRIES: u32 = 3;
/// CMD0 tries in [`SdCard::init`], [`CMD0_PAUSE_US`] apart.
const INIT_CMD0_TRIES: u32 = 10;
const CMD0_PAUSE_US: u32 = 1_000;
/// Bytes of clocks with the card deselected before its first command (the card needs 74).
const POWER_UP_BYTES: usize = 10;
/// Bytes read while waiting for an R1 (the card answers within 8).
const NCR_MAX: usize = 10;
/// Most single-byte polls a token wait makes: [`TOKEN_TIMEOUT_US`] at 20 MHz (0.4 µs a byte),
/// never reached before the time limit on a link with a working clock.
const TOKEN_POLLS_MAX: u32 = 250_000;

/// R1 bits.
const R1_IDLE: u8 = 0x01;
const R1_ILLEGAL: u8 = 0x04;
const R1_CRC: u8 = 0x08;
/// R1 "address error": also what [`SdCard`] reports for a block past the end of the card.
pub const R1_ADDRESS_ERROR: u8 = 0x20;

/// Data start token (single-block read and write).
const TOKEN_START: u8 = 0xFE;
/// Data response "accepted" and "CRC error" (low five bits).
const DATA_ACCEPTED: u8 = 0x05;
const DATA_CRC_ERROR: u8 = 0x0B;
/// CMD8 argument: 2.7-3.6 V and the check pattern.
const CMD8_ARG: u32 = 0x1AA;

/// The bus clock for one [`SdLink::session`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Speed {
    /// At most 400 kHz: until the card has left its idle state.
    Init400k,
    /// 20 MHz: once the card has started.
    Fast20M,
}

/// Why the link could not run a session or a transfer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LinkError {
    /// The bus is not set up.
    NoBus,
    /// The bus stayed taken by another device.
    Busy,
    /// The SPI peripheral refused a transfer.
    Transfer,
}

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NoBus => "the SPI bus is not set up",
            Self::Busy => "the SPI bus stayed taken",
            Self::Transfer => "SPI transfer failed",
        })
    }
}

impl core::error::Error for LinkError {}

/// The card's transfers inside one [`SdLink::session`], with the card selected.
pub trait SdIo {
    /// Sends `bytes`; what the card sends meanwhile is dropped.
    ///
    /// # Errors
    ///
    /// [`LinkError`] when the transfer failed.
    fn write(&mut self, bytes: &[u8]) -> Result<(), LinkError>;

    /// Reads `buf.len()` bytes while sending 0xFF (the card needs its data-in line high while
    /// it answers). Whatever `buf` held before is ignored.
    ///
    /// # Errors
    ///
    /// [`LinkError`] when the transfer failed.
    fn read(&mut self, buf: &mut [u8]) -> Result<(), LinkError>;

    /// A monotonic clock in microseconds (any origin), the same one as [`SdLink::now_us`].
    fn now_us(&self) -> u64;
}

/// The platform's side of the card: a chip select on a bus that may be shared.
///
/// Firmware implements it over its shared SPI bus (on the T-Deck: `fw-esp`'s
/// `shared_spi::SdSpi`, whose `session`, `idle_clocks`, `delay_us` and `wait_ready` map onto
/// these one to one; its `SdIo` implements [`SdIo`] and its `LinkError` maps onto
/// [`LinkError`]). Tests implement it with a simulated card.
///
/// Everything here is blocking. [`SdCard`] calls it from one task only.
pub trait SdLink {
    /// Runs `f` with the card selected at `speed`: takes the bus, sets the clock, drives the
    /// chip select low, runs `f`, drives it high, sends one more byte of clocks (so the card
    /// lets go of its data-out line) and releases the bus. `f` is called exactly once.
    ///
    /// [`SdCard`] puts at most one command, or one command and one data block, in a session.
    ///
    /// # Errors
    ///
    /// [`LinkError`] when the bus could not be had (then `f` did not run) or the closing
    /// clocks failed.
    fn session<R>(
        &mut self,
        speed: Speed,
        f: &mut dyn FnMut(&mut dyn SdIo) -> R,
    ) -> Result<R, LinkError>;

    /// Sends `bytes` bytes of 0xFF at `speed` with the card (and every other device on the bus)
    /// deselected: the card's power-up clocks.
    ///
    /// # Errors
    ///
    /// [`LinkError`].
    fn idle_clocks(&mut self, speed: Speed, bytes: usize) -> Result<(), LinkError>;

    /// Waits `us` microseconds without holding the bus.
    fn delay_us(&mut self, us: u32);

    /// A monotonic clock in microseconds (any origin).
    fn now_us(&self) -> u64;

    /// Waits until the card has finished programming a written block: polls its data-out line
    /// in short sessions at [`Speed::Fast20M`] (high = ready), with the bus released for
    /// `poll_us` between them, for at most `timeout_ms`. Returns whether the card got ready in
    /// time.
    ///
    /// The provided version does exactly that with [`session`](Self::session),
    /// [`delay_us`](Self::delay_us) and [`now_us`](Self::now_us); a link overrides it to record
    /// the wait in its own statistics, keeping the bus released between polls.
    ///
    /// # Errors
    ///
    /// [`LinkError`].
    fn wait_ready(&mut self, poll_us: u32, timeout_ms: u32) -> Result<bool, LinkError> {
        let start = self.now_us();
        let timeout = u64::from(timeout_ms) * 1000;
        // Each poll waits at least `poll_us`, so the bound only matters if the clock stops.
        let polls = timeout / u64::from(poll_us.max(1)) + 2;
        for _ in 0..polls {
            if self.session(Speed::Fast20M, &mut probe_ready)?? {
                return Ok(true);
            }
            if self.now_us().saturating_sub(start) >= timeout {
                break;
            }
            self.delay_us(poll_us);
        }
        Ok(false)
    }
}

/// One busy poll: the first byte after the chip select goes low may still show the line
/// floating up, the card drives it low again within a byte while it is busy.
fn probe_ready(io: &mut dyn SdIo) -> Result<bool, LinkError> {
    let mut b = [0xFF; 2];
    io.read(&mut b)?;
    Ok(b[1] == 0xFF)
}

/// What went wrong with the card.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CardError {
    /// No card answered (none inserted, or it was removed).
    NoCard,
    /// The card did not finish in time: start-up, a read's data token, or a write's busy time.
    Timeout,
    /// A data block failed its CRC twice (read, or the card refused the written block's CRC).
    Crc,
    /// The card refused: the R1 or R2 of a command, a data error token, a data response other
    /// than "accepted", an unsupported card (a wrong CMD8 echo, CSD or OCR), or
    /// [`R1_ADDRESS_ERROR`] for a block past the end of the card.
    Rejected(u8),
    /// The link failed.
    Link(LinkError),
}

impl From<LinkError> for CardError {
    fn from(e: LinkError) -> Self {
        Self::Link(e)
    }
}

impl fmt::Display for CardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoCard => f.write_str("no card answered"),
            Self::Timeout => f.write_str("the card did not answer in time"),
            Self::Crc => f.write_str("card data CRC error"),
            Self::Rejected(b) => write!(f, "the card refused (0x{b:02X})"),
            Self::Link(e) => write!(f, "card link: {e}"),
        }
    }
}

impl core::error::Error for CardError {}

/// The kind of card [`SdCard::init`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CardKind {
    /// Standard capacity, version 1 (no CMD8): byte addresses.
    Sdsc1,
    /// Standard capacity, version 2: byte addresses.
    Sdsc2,
    /// High or extended capacity (SDHC/SDXC): block addresses.
    Sdhc,
}

/// A failure inside the driver, and whether it is worth one more try.
#[derive(Clone, Copy, Debug)]
struct Fail {
    err: CardError,
    retry: bool,
}

impl Fail {
    const fn hard(err: CardError) -> Self {
        Self { err, retry: false }
    }

    const fn soft(err: CardError) -> Self {
        Self { err, retry: true }
    }

    /// An R1 with error bits: a CRC error on the command line is worth one more try.
    const fn r1(r1: u8) -> Self {
        Self {
            err: CardError::Rejected(r1),
            retry: r1 & R1_CRC != 0,
        }
    }
}

impl From<LinkError> for Fail {
    fn from(e: LinkError) -> Self {
        Self::hard(CardError::Link(e))
    }
}

/// CRC7 of a command frame, shifted, with the end bit.
fn crc7(bytes: &[u8]) -> u8 {
    let mut crc = 0u8;
    for &b in bytes {
        let mut d = b;
        for _ in 0..8 {
            crc <<= 1;
            if (d ^ crc) & 0x80 != 0 {
                crc ^= 0x09;
            }
            d <<= 1;
        }
    }
    (crc << 1) | 1
}

/// CRC16-CCITT (XModem) of a data block, as the card sends it.
fn crc16(bytes: &[u8]) -> u16 {
    let mut crc = 0u16;
    for &b in bytes {
        crc ^= u16::from(b) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// Sends a command (one byte of clocks first) and returns its R1.
fn cmd(io: &mut dyn SdIo, index: u8, arg: u32) -> Result<u8, Fail> {
    let [a, b, c, d] = arg.to_be_bytes();
    let head = [0x40 | index, a, b, c, d];
    io.write(&[0xFF, head[0], a, b, c, d, crc7(&head)])?;
    let mut r1 = [0xFF];
    for _ in 0..NCR_MAX {
        io.read(&mut r1)?;
        if r1[0] & 0x80 == 0 {
            return Ok(r1[0]);
        }
    }
    Err(Fail::hard(CardError::NoCard))
}

/// [`cmd`] that must answer R1 = 0.
fn cmd_ok(io: &mut dyn SdIo, index: u8, arg: u32) -> Result<(), Fail> {
    match cmd(io, index, arg)? {
        0 => Ok(()),
        r1 => Err(Fail::r1(r1)),
    }
}

/// Reads one data block: waits up to `timeout_us` for the start token, then `buf` and its
/// CRC16, which must match.
fn read_data(io: &mut dyn SdIo, buf: &mut [u8], timeout_us: u64) -> Result<(), Fail> {
    let start = io.now_us();
    let mut b = [0xFF];
    let mut polls = 0u32;
    loop {
        io.read(&mut b)?;
        if b[0] != 0xFF {
            break;
        }
        polls += 1;
        if polls >= TOKEN_POLLS_MAX || io.now_us().saturating_sub(start) >= timeout_us {
            return Err(Fail::hard(CardError::Timeout));
        }
    }
    if b[0] != TOKEN_START {
        // An error token (or line noise): worth one more try.
        return Err(Fail::soft(CardError::Rejected(b[0])));
    }
    io.read(buf)?;
    let mut crc = [0u8; 2];
    io.read(&mut crc)?;
    if u16::from_be_bytes(crc) != crc16(buf) {
        return Err(Fail::soft(CardError::Crc));
    }
    Ok(())
}

/// Runs `f` in one session and folds the link's error in.
fn run<L: SdLink, T>(
    link: &mut L,
    speed: Speed,
    f: &mut dyn FnMut(&mut dyn SdIo) -> Result<T, Fail>,
) -> Result<T, Fail> {
    link.session(speed, f)?
}

/// Runs `op`, and once more if it failed with a retryable error. Counts the retries.
fn attempt<T>(
    retries: &Cell<u32>,
    mut op: impl FnMut() -> Result<T, Fail>,
) -> Result<T, CardError> {
    match op() {
        Err(f) if f.retry => {
            retries.set(retries.get().saturating_add(1));
            op().map_err(|f| f.err)
        }
        r => r.map_err(|f| f.err),
    }
}

/// The card's size in 512-byte blocks from its CSD (structure version 1 or 2). `None` for
/// another structure or an empty card.
fn csd_blocks(csd: &[u8; 16]) -> Option<u32> {
    let blocks = match csd[0] >> 6 {
        1 => {
            let c_size =
                (u32::from(csd[7] & 0x3F) << 16) | (u32::from(csd[8]) << 8) | u32::from(csd[9]);
            (c_size + 1).saturating_mul(1024)
        }
        0 => {
            let read_bl_len = u32::from(csd[5] & 0x0F);
            let c_size = (u64::from(csd[6] & 0x03) << 10)
                | (u64::from(csd[7]) << 2)
                | u64::from(csd[8] >> 6);
            let mult = (u32::from(csd[9] & 0x03) << 1) | u32::from(csd[10] >> 7);
            // At most 2^12 << (7 + 2 + 15) = 2^36 bytes: fits a u64.
            let bytes = (c_size + 1) << (mult + 2 + read_bl_len);
            u32::try_from(bytes / 512).unwrap_or(u32::MAX)
        }
        _ => return None,
    };
    (blocks > 0).then_some(blocks)
}

/// Puts the card in SPI mode: power-up clocks, then CMD0 until it answers "idle", up to `tries`
/// times, `pause_us` apart.
fn go_idle<L: SdLink>(link: &mut L, tries: u32, pause_us: u32) -> Result<(), CardError> {
    link.idle_clocks(Speed::Init400k, POWER_UP_BYTES)?;
    let mut last = CardError::NoCard;
    for i in 0..tries {
        if i > 0 && pause_us > 0 {
            link.delay_us(pause_us);
        }
        match run(link, Speed::Init400k, &mut |io| cmd(io, 0, 0)) {
            Ok(R1_IDLE) => return Ok(()),
            Ok(r1) => last = CardError::Rejected(r1),
            Err(
                f @ Fail {
                    err: CardError::Link(_),
                    ..
                },
            ) => return Err(f.err),
            Err(f) => last = f.err,
        }
    }
    Err(last)
}

/// The microSD card as an [`embedded_sdmmc::BlockDevice`], over an [`SdLink`].
///
/// `embedded-sdmmc` calls the device through `&self`, so the link sits in a `RefCell`; the card
/// is used from one task.
pub struct SdCard<L: SdLink> {
    link: RefCell<L>,
    kind: CardKind,
    blocks: u32,
    csd: [u8; 16],
    cid: [u8; 16],
    /// The last write timed out with the card still busy: wait for it before the next command
    /// (a busy card holds its data-out line low, which would read as R1 = 0).
    busy: Cell<bool>,
    /// Blocks and commands tried a second time.
    retries: Cell<u32>,
}

impl<L: SdLink> fmt::Debug for SdCard<L> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SdCard")
            .field("kind", &self.kind)
            .field("blocks", &self.blocks)
            .field("retries", &self.retries.get())
            .finish_non_exhaustive()
    }
}

impl<L: SdLink> SdCard<L> {
    /// Puts the card into SPI mode so that it ignores the other devices' traffic on the bus:
    /// 80 clocks at 400 kHz with every chip select high, then CMD0 until the card answers
    /// "idle" (three tries). Call it before anything else uses the bus after power-up; the
    /// card is started fully later by [`init`](Self::init).
    ///
    /// # Errors
    ///
    /// [`CardError::NoCard`] when nothing answered, [`CardError::Rejected`] with the last R1
    /// when a card answered but not "idle", [`CardError::Link`].
    pub fn wake(link: &mut L) -> Result<(), CardError> {
        go_idle(link, WAKE_TRIES, 0)
    }

    /// Starts the card: power-up clocks and CMD0, CMD8, ACMD41 until ready (each command its
    /// own session, polls [`Speed::Init400k`] 5 ms apart), CMD58 (capacity class), CMD16 on a
    /// standard-capacity card, CMD59 (CRC checking on), then the CSD (size) and CID at
    /// [`Speed::Fast20M`]. Takes at most about [`INIT_TIMEOUT_US`].
    ///
    /// # Errors
    ///
    /// The link back, with [`CardError::NoCard`] (nothing answered), [`CardError::Timeout`]
    /// (the card never got ready), [`CardError::Rejected`] (it refused a command or is not a
    /// usable card), [`CardError::Crc`] or [`CardError::Link`].
    pub fn init(link: L) -> Result<Self, (L, CardError)> {
        let mut link = link;
        let retries = Cell::new(0);
        match Self::start(&mut link, &retries) {
            Ok((kind, blocks, csd, cid)) => Ok(Self {
                link: RefCell::new(link),
                kind,
                blocks,
                csd,
                cid,
                busy: Cell::new(false),
                retries,
            }),
            Err(e) => Err((link, e)),
        }
    }

    fn start(
        link: &mut L,
        retries: &Cell<u32>,
    ) -> Result<(CardKind, u32, [u8; 16], [u8; 16]), CardError> {
        let start = link.now_us();
        let elapsed = |link: &L| link.now_us().saturating_sub(start);
        go_idle(link, INIT_CMD0_TRIES, CMD0_PAUSE_US)?;

        // CMD8: a version 2 card echoes the voltage and check pattern; an older one calls the
        // command illegal.
        let version2 = attempt(retries, || {
            run(link, Speed::Init400k, &mut |io| {
                let r1 = cmd(io, 8, CMD8_ARG)?;
                if r1 & R1_CRC != 0 {
                    return Err(Fail::r1(r1));
                }
                if r1 & R1_ILLEGAL != 0 {
                    return Ok(false);
                }
                if r1 != R1_IDLE {
                    return Err(Fail::r1(r1));
                }
                let mut r7 = [0u8; 4];
                io.read(&mut r7)?;
                // R7 has no CRC in SPI mode: a wrong echo may be noise, so try once more.
                if r7[2] & 0x0F != 0x01 || r7[3] != 0xAA {
                    return Err(Fail::soft(CardError::Rejected(r7[3])));
                }
                Ok(true)
            })
        })?;

        // ACMD41 (CMD55, then CMD41 with HCS on a version 2 card) until the card leaves idle.
        let hcs = if version2 { 1 << 30 } else { 0 };
        let polls = INIT_TIMEOUT_US / u64::from(ACMD41_POLL_US) + 1;
        let mut ready = false;
        for _ in 0..polls {
            let acmd = |io: &mut dyn SdIo, index: u8, arg: u32| -> Result<u8, Fail> {
                let r1 = cmd(io, index, arg)?;
                if r1 & !R1_IDLE != 0 {
                    return Err(Fail::r1(r1));
                }
                Ok(r1)
            };
            let r1 = attempt(retries, || {
                run(link, Speed::Init400k, &mut |io| acmd(io, 55, 0))?;
                run(link, Speed::Init400k, &mut |io| acmd(io, 41, hcs))
            })?;
            if r1 == 0 {
                ready = true;
                break;
            }
            if elapsed(link) + u64::from(ACMD41_POLL_US) > INIT_TIMEOUT_US {
                break;
            }
            link.delay_us(ACMD41_POLL_US);
        }
        if !ready {
            return Err(CardError::Timeout);
        }

        // CMD58: the card capacity status bit, valid once the power-up status bit is set.
        let kind = if version2 {
            let ocr = attempt(retries, || {
                run(link, Speed::Init400k, &mut |io| {
                    cmd_ok(io, 58, 0)?;
                    let mut ocr = [0u8; 4];
                    io.read(&mut ocr)?;
                    if ocr[0] & 0x80 == 0 {
                        return Err(Fail::soft(CardError::Rejected(ocr[0])));
                    }
                    Ok(ocr)
                })
            })?;
            if ocr[0] & 0x40 != 0 {
                CardKind::Sdhc
            } else {
                CardKind::Sdsc2
            }
        } else {
            CardKind::Sdsc1
        };
        if kind != CardKind::Sdhc {
            attempt(retries, || {
                run(link, Speed::Init400k, &mut |io| cmd_ok(io, 16, 512))
            })?;
        }
        // CRC checking on; a card that refuses it (not expected) works without.
        match attempt(retries, || {
            run(link, Speed::Init400k, &mut |io| cmd_ok(io, 59, 1))
        }) {
            Ok(()) | Err(CardError::Rejected(_)) => {}
            Err(e) => return Err(e),
        }

        let mut csd = [0u8; 16];
        let mut cid = [0u8; 16];
        for (index, buf) in [(9u8, &mut csd), (10u8, &mut cid)] {
            let timeout = TOKEN_TIMEOUT_US.min(INIT_TIMEOUT_US.saturating_sub(elapsed(link)));
            attempt(retries, || {
                run(link, Speed::Fast20M, &mut |io| {
                    cmd_ok(io, index, 0)?;
                    read_data(io, &mut buf[..], timeout)
                })
            })?;
        }
        let blocks = csd_blocks(&csd).ok_or(CardError::Rejected(csd[0]))?;
        Ok((kind, blocks, csd, cid))
    }

    /// The kind of card.
    pub fn kind(&self) -> CardKind {
        self.kind
    }

    /// The card's size in 512-byte blocks (from its CSD).
    pub fn block_count(&self) -> u32 {
        self.blocks
    }

    /// The card's CSD register.
    pub fn csd(&self) -> &[u8; 16] {
        &self.csd
    }

    /// The card's CID register (manufacturer, product, serial number).
    pub fn cid(&self) -> &[u8; 16] {
        &self.cid
    }

    /// Commands and blocks tried a second time since [`init`](Self::init) (CRC and token
    /// errors), including those during start-up.
    pub fn retries(&self) -> u32 {
        self.retries.get()
    }

    /// Gives the link back.
    pub fn into_link(self) -> L {
        self.link.into_inner()
    }

    /// The command argument for block `idx`.
    fn address(&self, idx: u32) -> Result<u32, CardError> {
        if idx >= self.blocks {
            return Err(CardError::Rejected(R1_ADDRESS_ERROR));
        }
        match self.kind {
            CardKind::Sdhc => Ok(idx),
            CardKind::Sdsc1 | CardKind::Sdsc2 => idx
                .checked_mul(512)
                .ok_or(CardError::Rejected(R1_ADDRESS_ERROR)),
        }
    }

    /// Waits out a busy time left over from a write that timed out.
    fn settle(&self, link: &mut L) -> Result<(), CardError> {
        if self.busy.get() {
            if !link.wait_ready(BUSY_POLL_US, WRITE_BUSY_TIMEOUT_MS)? {
                return Err(CardError::Timeout);
            }
            self.busy.set(false);
        }
        Ok(())
    }

    fn read_one(
        &self,
        link: &mut L,
        idx: u32,
        buf: &mut [u8; Block::LEN],
    ) -> Result<(), CardError> {
        let addr = self.address(idx)?;
        self.settle(link)?;
        attempt(&self.retries, || {
            run(link, Speed::Fast20M, &mut |io| {
                cmd_ok(io, 17, addr)?;
                read_data(io, &mut buf[..], TOKEN_TIMEOUT_US)
            })
        })
    }

    fn write_one(&self, link: &mut L, idx: u32, data: &[u8; Block::LEN]) -> Result<(), CardError> {
        let addr = self.address(idx)?;
        let crc = crc16(data).to_be_bytes();
        self.settle(link)?;
        attempt(&self.retries, || {
            // One session: the command, the block, the data response and a first busy probe.
            let (resp, ready) = run(link, Speed::Fast20M, &mut |io| {
                cmd_ok(io, 24, addr)?;
                io.write(&[0xFF, TOKEN_START])?;
                io.write(data)?;
                io.write(&crc)?;
                let mut r = [0xFF; 3];
                io.read(&mut r)?;
                Ok((r[0], r[2] == 0xFF))
            })?;
            // The busy time with the bus released (also after a refused block: the card may
            // still be busy, and a retry must not start before it is done).
            if !ready && !link.wait_ready(BUSY_POLL_US, WRITE_BUSY_TIMEOUT_MS)? {
                self.busy.set(true);
                return Err(Fail::hard(CardError::Timeout));
            }
            match resp & 0x1F {
                DATA_ACCEPTED => {}
                DATA_CRC_ERROR => return Err(Fail::soft(CardError::Crc)),
                other => return Err(Fail::soft(CardError::Rejected(other))),
            }
            // CMD13: did programming succeed?
            let (r1, r2) = run(link, Speed::Fast20M, &mut |io| {
                let r1 = cmd(io, 13, 0)?;
                let mut r2 = [0xFF];
                io.read(&mut r2)?;
                Ok((r1, r2[0]))
            })?;
            if r1 != 0 {
                return Err(Fail::r1(r1));
            }
            if r2 != 0 {
                return Err(Fail::hard(CardError::Rejected(r2)));
            }
            Ok(())
        })
    }

    fn link(&self) -> Result<core::cell::RefMut<'_, L>, CardError> {
        // Only reachable by re-entering the device from inside a link call.
        self.link
            .try_borrow_mut()
            .map_err(|_| CardError::Link(LinkError::Busy))
    }
}

/// Block `start + i`, or an address error past `u32`.
fn block_at(start: BlockIdx, i: usize) -> Result<u32, CardError> {
    u32::try_from(i)
        .ok()
        .and_then(|i| start.0.checked_add(i))
        .ok_or(CardError::Rejected(R1_ADDRESS_ERROR))
}

impl<L: SdLink> crate::Clock for SdCard<L> {
    fn now_us(&self) -> u64 {
        // The link is only in use inside a call of the device.
        self.link.try_borrow().map_or(0, |l| l.now_us())
    }
}

impl<L: SdLink> BlockDevice for SdCard<L> {
    type Error = CardError;

    fn read(&self, blocks: &mut [Block], start: BlockIdx) -> Result<(), CardError> {
        let mut link = self.link()?;
        for (i, block) in blocks.iter_mut().enumerate() {
            self.read_one(&mut link, block_at(start, i)?, &mut block.contents)?;
        }
        Ok(())
    }

    fn write(&self, blocks: &[Block], start: BlockIdx) -> Result<(), CardError> {
        let mut link = self.link()?;
        for (i, block) in blocks.iter().enumerate() {
            self.write_one(&mut link, block_at(start, i)?, &block.contents)?;
        }
        Ok(())
    }

    fn num_blocks(&self) -> Result<BlockCount, CardError> {
        Ok(BlockCount(self.blocks))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc7_known_frames() {
        // CMD0 and CMD8(0x1AA) carry these fixed CRCs on every card.
        assert_eq!(crc7(&[0x40, 0, 0, 0, 0]), 0x95);
        assert_eq!(crc7(&[0x48, 0, 0, 0x01, 0xAA]), 0x87);
    }

    #[test]
    fn crc16_known_block() {
        // 512 bytes of 0xFF: the value from the SD specification.
        assert_eq!(crc16(&[0xFF; 512]), 0x7FA1);
        assert_eq!(crc16(b"123456789"), 0x31C3);
    }

    #[test]
    fn csd_sizes() {
        let mut v2 = [0u8; 16];
        v2[0] = 0x40;
        v2[9] = 59; // (59 + 1) * 1024 blocks = 30 MiB
        assert_eq!(csd_blocks(&v2), Some(61_440));
        let mut v1 = [0u8; 16];
        v1[5] = 9; // 512-byte read blocks
        v1[7] = 0x3F; // c_size = 0xFC => 253 (with csd[8] top bits 01)
        v1[8] = 0x40;
        v1[9] = 0x03; // mult = 7 with csd[10] top bit
        v1[10] = 0x80;
        assert_eq!(csd_blocks(&v1), Some((0xFD + 1) * 512));
        // The largest v1 values do not overflow.
        let mut big = [0xFFu8; 16];
        big[0] = 0x00;
        // 4096 << 24 bytes = 64 GiB.
        assert_eq!(csd_blocks(&big), Some(1 << 27));
        let mut v3 = [0u8; 16];
        v3[0] = 0x80;
        assert_eq!(csd_blocks(&v3), None);
    }
}
