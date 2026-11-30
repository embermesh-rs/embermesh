//! The XIAO's external QSPI flash as littlefs `/ext`.
//!
//! The part is a Puya P25Q16H: 2 MB, 4096-byte sectors, 256-byte pages, JEDEC id `85 60 15`
//! (ZephCore's `qspi-ext.dtsi` and the XIAO devicetree: `readoc = "fastread"`, `writeoc = "pp"`,
//! 16 MHz, deep power-down capable). The whole part is one partition, 512 blocks.
//!
//! `embassy-nrf`'s `Qspi` sets the peripheral and the pins up. The data and instruction transfers
//! go through the PAC instead, for three reasons the driver's blocking calls do not meet:
//!
//! - they spin forever when the flash does not answer (here: [`FlashFault::Timeout`] after a
//!   bound, and the driver then refuses everything);
//! - `custom_instruction` always sends WREN and polls the write-in-progress bit first, which
//!   hangs on a part in deep power-down (the release opcode `0xAB` must go out bare);
//! - reads, writes and erases there assert on alignment; here every transfer goes through a
//!   4-byte aligned 64-byte bounce buffer, so callers may pass any slice.
//!
//! Order of events at start: release deep power-down (`0xAB`), wait 50 us, wait for a write in
//! progress left by a reset during an erase, read the JEDEC id and require `85 60 15`. A part
//! that fails the check is never written (the constructor fails).
//!
//! All blocking: a sector erase takes 30 to 300 ms with the CPU polling, which is fine for the
//! BLE link (MPSL runs in interrupts) and is why `/ext` is formatted and mounted per operation.
//! No `unsafe` is needed: the PAC register accessors are safe.

use core::sync::atomic::{Ordering, compiler_fence};

use em_app::storage::{BlockDevice, FlashFault};
use embassy_nrf::interrupt::typelevel::{Binding, QSPI as QspiIrq};
use embassy_nrf::pac;
use embassy_nrf::pac::qspi::vals;
use embassy_nrf::peripherals::QSPI;
use embassy_nrf::qspi::{Config, Frequency, InterruptHandler, Qspi, ReadOpcode, WriteOpcode};
use embassy_time::{Duration, Instant, block_for};

use super::QspiParts;

/// Bytes of the partition: the whole flash (2 MB on both the XIAO's P25Q16H and the T-Echo's
/// MX25R1635F).
pub const CAPACITY: u32 = 0x20_0000;
/// Bytes of an erase block.
pub const SECTOR: u32 = 4096;
/// Bytes of a program page; one DMA write never crosses a page.
const PAGE: u32 = 256;
/// Bytes of the bounce buffer (one read transfer; littlefs reads in cache-size pieces).
const BOUNCE: usize = 64;
/// Deep power-down release time the XIAO devicetree uses, microseconds.
const T_EXIT_DPD_US: u64 = 50;
/// Deep power-down entry time (`t-enter-dpd = 3000` ns), rounded up, microseconds.
const T_ENTER_DPD_US: u64 = 5;

/// Bound of one instruction (JEDEC id, release, power-down), milliseconds.
const TIMEOUT_INSTR_MS: u64 = 50;
/// Bound of a 64-byte read, milliseconds.
const TIMEOUT_READ_MS: u64 = 100;
/// Bound of a page program (typical 0.4 ms, maximum 3 ms), milliseconds.
const TIMEOUT_WRITE_MS: u64 = 100;
/// Bound of a sector erase (maximum 300 ms), milliseconds.
const TIMEOUT_ERASE_MS: u64 = 1000;
/// Bound of waiting for a write in progress that a reset interrupted, milliseconds.
const TIMEOUT_IDLE_MS: u64 = 2000;

/// Why [`QspiExt::new`] or [`QspiExt::wake`] failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QspiError {
    /// The id read is not the board's (nothing answered gives `ff ff ff` or `00 00 00`). The
    /// flash is left alone.
    BadJedec([u8; 3]),
    /// A transfer failed.
    Fault(FlashFault),
}

impl From<FlashFault> for QspiError {
    fn from(f: FlashFault) -> Self {
        Self::Fault(f)
    }
}

/// The DMA bounce buffer: EasyDMA needs 4-byte aligned RAM.
#[repr(align(4))]
#[derive(Debug)]
struct Bounce([u8; BOUNCE]);

/// The P25Q16H on the XIAO as a [`BlockDevice`]: 512 blocks of 4096 bytes, read and program
/// size 16 (littlefs's), at partition offset 0.
pub struct QspiExt {
    /// Keeps the peripheral enabled and the pins configured for as long as we live.
    _qspi: Qspi<'static>,
    bounce: Bounce,
    asleep: bool,
    /// The JEDEC ids the part may answer with.
    jedec: &'static [[u8; 3]],
    /// Called before every sector erase so a long erase or format keeps the watchdog fed.
    kick: fn(),
    /// A transfer timed out: the peripheral may still be busy, so nothing more is attempted.
    broken: bool,
    /// The JEDEC id the part answered with at the last wake (zeros before the first).
    id: [u8; 3],
}

impl core::fmt::Debug for QspiExt {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("QspiExt")
            .field("asleep", &self.asleep)
            .field("broken", &self.broken)
            .finish_non_exhaustive()
    }
}

fn no_kick() {}

fn config() -> Config {
    let mut c = Config::default();
    c.read_opcode = ReadOpcode::Fastread;
    c.write_opcode = WriteOpcode::Pp;
    c.write_page_size = embassy_nrf::qspi::WritePageSize::_256bytes;
    c.frequency = Frequency::M16;
    c.capacity = CAPACITY;
    // Deep power-down is driven by hand (opcodes 0xAB and 0xB9); the peripheral's own DPM
    // handling stays off.
    c.deep_power_down = None;
    c
}

/// Waits for the READY event.
fn wait_ready(timeout_ms: u64) -> Result<(), FlashFault> {
    let start = Instant::now();
    let limit = Duration::from_millis(timeout_ms);
    while pac::QSPI.events_ready().read() == 0 {
        // A sector erase takes up to 300 ms with the CPU polling here: keep a running watchdog fed
        // (bounded by the timeout below, so a dead flash still ends in a reset).
        crate::chip::wdt::kick();
        if start.elapsed() > limit {
            return Err(FlashFault::Timeout);
        }
    }
    Ok(())
}

/// Largest piece of `remaining` bytes at `addr` one bounce transfer carries: at most the bounce
/// size and never across a page boundary (for writes; reads use the same rule for simplicity).
fn piece(addr: u32, remaining: usize) -> usize {
    let to_page_end = (PAGE - addr % PAGE) as usize;
    remaining.min(BOUNCE).min(to_page_end)
}

impl QspiExt {
    /// Brings the flash up: peripheral and pins, deep power-down release, JEDEC check.
    ///
    /// `irq` is the firmware's binding of the QSPI interrupt to `embassy_nrf::qspi::
    /// InterruptHandler`; the interrupt is never armed after the driver's own start-up (all
    /// transfers poll), but the peripheral driver needs the binding to exist.
    ///
    /// # Errors
    ///
    /// [`QspiError::BadJedec`] if the part is not the board's (nothing is written);
    /// [`QspiError::Fault`] if the part does not answer.
    pub fn new(
        parts: QspiParts,
        irq: impl Binding<QspiIrq, InterruptHandler<QSPI>> + 'static,
    ) -> Result<Self, QspiError> {
        let qspi = Qspi::new(
            parts.qspi,
            irq,
            parts.sck,
            parts.csn,
            parts.io0,
            parts.io1,
            parts.io2,
            parts.io3,
            config(),
        );
        let mut this = Self {
            jedec: parts.jedec,
            _qspi: qspi,
            bounce: Bounce([0; BOUNCE]),
            asleep: true,
            kick: no_kick,
            broken: false,
            id: [0; 3],
        };
        this.wake()?;
        Ok(this)
    }

    /// Sets the watchdog hook called before each sector erase (a 2 MB wipe takes about 25 s
    /// against a 30 s watchdog); the firmware passes `crate::chip::wdt::kick`.
    pub fn set_kick(&mut self, kick: fn()) {
        self.kick = kick;
    }

    /// Whether the flash is in deep power-down.
    pub fn is_asleep(&self) -> bool {
        self.asleep
    }

    /// One instruction: `opcode`, up to 8 bytes out (`req`), up to 8 bytes back (`resp`).
    /// `wren` sends write enable first; `wipwait` waits for a write in progress first.
    fn instruction(
        &mut self,
        opcode: u8,
        req: &[u8],
        resp: &mut [u8],
        wren: bool,
        wipwait: bool,
    ) -> Result<(), FlashFault> {
        let len = req.len().max(resp.len());
        if len > 8 {
            return Err(FlashFault::OutOfRange);
        }
        let mut dat = [0u32; 2];
        for (i, b) in req.iter().enumerate() {
            dat[i / 4] |= u32::from(*b) << ((i % 4) * 8);
        }
        let r = pac::QSPI;
        r.cinstrdat0().write(|w| w.0 = dat[0]);
        r.cinstrdat1().write(|w| w.0 = dat[1]);
        r.events_ready().write_value(0);
        r.cinstrconf().write(|w| {
            w.set_opcode(opcode);
            // 1 = opcode only; n + 1 = opcode and n data bytes. `len` <= 8 here.
            w.set_length(vals::Length::from_bits(len as u8 + 1));
            w.set_lio2(true);
            w.set_lio3(true);
            w.set_wipwait(wipwait);
            w.set_wren(wren);
            w.set_lfen(false);
            w.set_lfstop(false);
        });
        let waited = wait_ready(if wipwait {
            TIMEOUT_IDLE_MS
        } else {
            TIMEOUT_INSTR_MS
        });
        if let Err(e) = waited {
            self.broken = true;
            return Err(e);
        }
        let back = [r.cinstrdat0().read().0, r.cinstrdat1().read().0];
        for (i, b) in resp.iter_mut().enumerate() {
            *b = (back[i / 4] >> ((i % 4) * 8)) as u8;
        }
        Ok(())
    }

    /// Releases deep power-down, waits out a write in progress, and checks the JEDEC id.
    ///
    /// Called by [`QspiExt::new`] and, when the flash was put to sleep, by the next transfer.
    ///
    /// # Errors
    ///
    /// [`QspiError::BadJedec`] on a different part; [`QspiError::Fault`] on a transfer failure.
    pub fn wake(&mut self) -> Result<(), QspiError> {
        if self.broken {
            return Err(FlashFault::Failed.into());
        }
        // Bare: no WREN and no status poll, the part is not listening yet.
        self.instruction(0xAB, &[], &mut [], false, false)?;
        block_for(Duration::from_micros(T_EXIT_DPD_US));
        // A reset during an erase leaves the part busy for up to 300 ms; it ignores everything
        // else meanwhile. RDSR with the hardware poll waits for it.
        self.instruction(0x05, &[], &mut [0], false, true)?;
        let mut id = [0u8; 3];
        self.instruction(0x9F, &[], &mut id, false, false)?;
        if !self.jedec.contains(&id) {
            return Err(QspiError::BadJedec(id));
        }
        self.id = id;
        self.asleep = false;
        Ok(())
    }

    /// Overwrites the bounce buffer, which holds the last 64 bytes transferred.
    pub fn scrub(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.bounce.0);
    }

    /// The JEDEC id the part answered with (it matched one of the board's ids).
    pub fn jedec_id(&self) -> [u8; 3] {
        self.id
    }

    /// Puts the flash in deep power-down (`0xB9`), as repeater builds and System OFF want. The
    /// next transfer wakes it again.
    ///
    /// # Errors
    ///
    /// [`FlashFault`] if the instruction fails.
    pub fn power_down(&mut self) -> Result<(), FlashFault> {
        if self.asleep {
            return Ok(());
        }
        if self.broken {
            return Err(FlashFault::Failed);
        }
        self.instruction(0xB9, &[], &mut [], false, true)?;
        block_for(Duration::from_micros(T_ENTER_DPD_US));
        self.asleep = true;
        Ok(())
    }

    /// Common checks of a transfer: not broken, awake (waking it checks the id again).
    fn ready(&mut self) -> Result<(), FlashFault> {
        if self.broken {
            return Err(FlashFault::Failed);
        }
        if self.asleep {
            self.wake().map_err(|e| match e {
                QspiError::Fault(f) => f,
                QspiError::BadJedec(_) => FlashFault::Failed,
            })?;
        }
        Ok(())
    }

    /// Starts a DMA transfer and waits for it; `start` writes the registers and the task.
    fn transfer(
        &mut self,
        timeout_ms: u64,
        start: impl FnOnce(pac::qspi::Qspi, u32),
    ) -> Result<(), FlashFault> {
        let r = pac::QSPI;
        r.events_ready().write_value(0);
        compiler_fence(Ordering::SeqCst);
        start(r, self.bounce.0.as_ptr() as u32);
        let res = wait_ready(timeout_ms);
        compiler_fence(Ordering::SeqCst);
        if res.is_err() {
            self.broken = true;
        }
        res
    }
}

fn check_range(off: u32, len: usize) -> Result<(), FlashFault> {
    let len = u32::try_from(len).map_err(|_| FlashFault::OutOfRange)?;
    match off.checked_add(len) {
        Some(end) if end <= CAPACITY => Ok(()),
        _ => Err(FlashFault::OutOfRange),
    }
}

impl BlockDevice for QspiExt {
    const BLOCK_SIZE: usize = SECTOR as usize;
    const BLOCK_COUNT: usize = (CAPACITY / SECTOR) as usize;
    const READ_SIZE: usize = 16;
    const PROG_SIZE: usize = 16;

    fn power_down(&mut self) {
        // Best effort: the node is about to halt.
        let _ = QspiExt::power_down(self);
    }

    fn read(&mut self, off: u32, buf: &mut [u8]) -> Result<(), FlashFault> {
        check_range(off, buf.len())?;
        if buf.is_empty() {
            return Ok(());
        }
        self.ready()?;
        (self.kick)();
        let mut addr = off;
        let mut done = 0;
        while done < buf.len() {
            // The DMA wants a 4-byte aligned address and length: read a window around the piece.
            let head = (addr % 4) as usize;
            // Reads may cross pages (only programs may not).
            let n = (buf.len() - done).min(BOUNCE - head);
            let window = (head + n).next_multiple_of(4);
            let win_addr = addr - head as u32;
            self.transfer(TIMEOUT_READ_MS, |r, ptr| {
                r.read().src().write_value(win_addr);
                r.read().dst().write_value(ptr);
                r.read().cnt().write(|w| w.set_cnt(window as u32));
                r.tasks_readstart().write_value(1);
            })?;
            buf[done..done + n].copy_from_slice(&self.bounce.0[head..head + n]);
            done += n;
            addr += n as u32;
        }
        Ok(())
    }

    fn write(&mut self, off: u32, data: &[u8]) -> Result<(), FlashFault> {
        check_range(off, data.len())?;
        if !off.is_multiple_of(4) || !data.len().is_multiple_of(4) {
            return Err(FlashFault::Misaligned);
        }
        if data.is_empty() {
            return Ok(());
        }
        self.ready()?;
        let mut addr = off;
        let mut done = 0;
        while done < data.len() {
            let n = piece(addr, data.len() - done);
            self.bounce.0[..n].copy_from_slice(&data[done..done + n]);
            self.transfer(TIMEOUT_WRITE_MS, |r, ptr| {
                r.write().src().write_value(ptr);
                r.write().dst().write_value(addr);
                r.write().cnt().write(|w| w.set_cnt(n as u32));
                r.tasks_writestart().write_value(1);
            })?;
            done += n;
            addr += n as u32;
        }
        Ok(())
    }

    fn erase(&mut self, off: u32, len: u32) -> Result<(), FlashFault> {
        check_range(off, len as usize)?;
        if !off.is_multiple_of(SECTOR) || !len.is_multiple_of(SECTOR) {
            return Err(FlashFault::Misaligned);
        }
        if len == 0 {
            return Ok(());
        }
        self.ready()?;
        for sector in (off..off + len).step_by(SECTOR as usize) {
            (self.kick)();
            self.transfer(TIMEOUT_ERASE_MS, |r, _| {
                r.erase().ptr().write_value(sector);
                r.erase().len().write(|w| w.set_len(vals::Len::_4kb));
                r.tasks_erasestart().write_value(1);
            })?;
        }
        Ok(())
    }
}
