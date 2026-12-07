//! The `maint` tool image: a node-less image that lets a host read and write a node's bond
//! store, internal `/lfs` and external `/ext` flash over USB CDC, for backup and restore.
//!
//! It is flashed in place of the app (UF2, app area only) and never runs a node. What it is not:
//! no MPSL, no SoftDevice Controller, no radio, no BLE, no logging, no LoRa SPI. What it does:
//!
//! - USB CDC ACM, product string "EmberMesh Maint", the chip's device id as the serial number
//!   (the same serial the node and the bootloader drive use), speaking the frame protocol of
//!   `em-maint` (the request handler is [`crate::pure::maint`]);
//! - internal flash through the NVMC directly, `/ext` through the QSPI driver, offered only if
//!   the part answers with the board's JEDEC id;
//! - fixed windows (below); an offset outside its window is refused before any flash access;
//! - TO_BOOTLOADER and the 1200-baud touch reset into the UF2 bootloader.
//!
//! It never writes UICR and never touches the app area, the SoftDevice, the MBR or the bootloader:
//! the only flash addresses it can form are inside the three windows.
//!
//! Watchdog: the firmware never starts one here. If the bootloader left one running it cannot be
//! stopped, so a task feeds it (and INFO says so, `FLAG_WDT_RUNNING`, with its timeout). Long
//! flash operations feed it themselves: before each flash call, and inside the QSPI poll loop.
//! The longest stretch without a feed is one NVMC page erase (85 ms at most); a running watchdog
//! shorter than [`MIN_WDT_MS`] cannot cover it, so WRITE_SECTOR is refused (`FLAG_WRITE_DISABLED`,
//! `Status::Flash`, before any erase) and reads still work.
//!
//! Before a reset into the bootloader the buffers that held sector or READ data are zeroed.

use em_maint::args::{FLAG_WDT_RUNNING, FLAG_WRITE_DISABLED, Info, RegionInfo};
use em_maint::frame::{DecodeError, Receiver as FrameReceiver};
use em_maint::{MAX_FRAME, Region, SECTOR_LEN, Status};
use embassy_executor::{Executor, Spawner};
use embassy_futures::join::join;
use embassy_futures::select::{Either3, select3};
use embassy_nrf::usb::Driver as UsbDriverHal;
use embassy_nrf::usb::vbus_detect::SoftwareVbusDetect;
use embassy_nrf::{Peri, pac};
use embassy_time::Timer;
use embassy_usb::class::cdc_acm::{CdcAcmClass, ControlChanged, Receiver, Sender, State};
use embassy_usb::driver::EndpointError;
use embedded_storage::nor_flash::{NorFlash, ReadNorFlash};
use static_cell::StaticCell;
use zeroize::Zeroize;

use crate::board::BoardDef;
use crate::chip::irq::Irqs;
use crate::chip::layout::{BOND_LEN, BOND_START, LFS_LEN, LFS_START};
use crate::chip::wdt::kick;
use crate::chip::{BootRequest, ExtParts, ExtStore, RawFlash, WDT_REGS, soc};
use crate::pure::maint::{After, Flash, IoError, Maint};

/// USB product id of the maint image (the node images use 0x0004 and 0x0006).
const USB_PID: u16 = 0x0008;
/// The USB product string.
const PRODUCT: &str = "EmberMesh Maint";
/// Full speed bulk packet size.
const PACKET: usize = 64;
/// The line counts as idle after this long without a byte: input dropped after a bad frame
/// resumes being read.
const GAP_MS: u64 = 50;
/// The shortest running watchdog timeout that still allows writes: an NVMC page erase takes up to
/// 85 ms between feeds; this leaves a margin.
pub(crate) const MIN_WDT_MS: u32 = 200;
/// A half frame held this long with no more bytes is dropped.
const IDLE_MS: u64 = 500;
/// The host gets this long to take the reply before TO_BOOTLOADER resets.
const RESET_DELAY_MS: u64 = 100;
/// The 1200-baud touch (the host opens the port at this rate and closes it).
const TOUCH_BAUD: u32 = 1200;

/// Bytes of the external flash offered as `Region::Ext` (the whole part).
#[cfg(feature = "qspi")]
pub(crate) const EXT_LEN: u32 = crate::chip::qspi::CAPACITY;
/// No external flash driver in this image.
#[cfg(not(feature = "qspi"))]
pub(crate) const EXT_LEN: u32 = 0;

// The windows are the layout of the stores, nothing else. The numbers are the protocol's
// contract with the host; the constants come from the layout the node images use.
const _: () = assert!(BOND_START == 0xD_0000 && BOND_LEN == 0x4000);
const _: () = assert!(LFS_START == 0xD_4000 && LFS_LEN == 0x2_0000);
const _: () = assert!(BOND_START + BOND_LEN == LFS_START);
// Below the bootloader at 0xF4000, above every app.
const _: () = assert!(LFS_START + LFS_LEN <= 0xF_4000);
const _: () = assert!(
    (BOND_LEN as usize).is_multiple_of(SECTOR_LEN) && (LFS_LEN as usize).is_multiple_of(SECTOR_LEN)
);
const _: () = assert!((EXT_LEN as usize).is_multiple_of(SECTOR_LEN));

/// The flash behind the regions: the NVMC for the internal ones, QSPI for `/ext`.
pub(crate) struct Hw {
    pub(crate) nvmc: RawFlash,
    pub(crate) ext: Option<ExtStore>,
}

impl Hw {
    /// The absolute flash address of `offset..offset + len` in an internal region, or an error
    /// if the range is not inside its window (the handler has checked already; this is the
    /// second check, at the place that touches flash).
    fn internal(region: Region, offset: u32, len: usize) -> Result<u32, IoError> {
        let (start, window) = match region {
            Region::Bond => (BOND_START, BOND_LEN),
            Region::Lfs => (LFS_START, LFS_LEN),
            Region::Ext => return Err(IoError),
        };
        let end = u64::from(offset) + len as u64;
        if end > u64::from(window) {
            return Err(IoError);
        }
        Ok(start + offset)
    }

    fn ext(&mut self) -> Result<&mut ExtStore, IoError> {
        self.ext.as_mut().ok_or(IoError)
    }
}

impl Flash for Hw {
    fn read(&mut self, region: Region, offset: u32, buf: &mut [u8]) -> Result<(), IoError> {
        kick();
        if region == Region::Ext {
            return em_app::storage::BlockDevice::read(self.ext()?, offset, buf)
                .map_err(|_| IoError);
        }
        let addr = Self::internal(region, offset, buf.len())?;
        self.nvmc.read(addr, buf).map_err(|_| IoError)
    }

    fn erase_sector(&mut self, region: Region, offset: u32) -> Result<(), IoError> {
        kick();
        if region == Region::Ext {
            return em_app::storage::BlockDevice::erase(self.ext()?, offset, SECTOR_LEN as u32)
                .map_err(|_| IoError);
        }
        let addr = Self::internal(region, offset, SECTOR_LEN)?;
        self.nvmc
            .erase(addr, addr + SECTOR_LEN as u32)
            .map_err(|_| IoError)
    }

    fn program(&mut self, region: Region, offset: u32, data: &[u8]) -> Result<(), IoError> {
        kick();
        if region == Region::Ext {
            return em_app::storage::BlockDevice::write(self.ext()?, offset, data)
                .map_err(|_| IoError);
        }
        let addr = Self::internal(region, offset, data.len())?;
        self.nvmc.write(addr, data).map_err(|_| IoError)
    }

    fn scrub(&mut self) {
        #[cfg(feature = "qspi")]
        if let Some(e) = self.ext.as_mut() {
            e.scrub();
        }
    }
}

/// Opens the external flash if the board has one, the driver is in this image and the part
/// answers with one of the board's JEDEC ids. Anything else leaves `/ext` out.
#[cfg(feature = "qspi")]
pub(crate) fn open_ext(parts: Option<ExtParts>) -> Option<ExtStore> {
    let mut q = ExtStore::new(parts?, Irqs).ok()?;
    q.set_kick(kick);
    Some(q)
}

#[cfg(not(feature = "qspi"))]
pub(crate) fn open_ext(_parts: Option<ExtParts>) -> Option<ExtStore> {
    None
}

/// The chip's device id, most significant byte first: its hex form is the USB serial number.
fn device_id() -> [u8; 8] {
    let hi = pac::FICR.deviceid(1).read().to_be_bytes();
    let lo = pac::FICR.deviceid(0).read().to_be_bytes();
    [hi[0], hi[1], hi[2], hi[3], lo[0], lo[1], lo[2], lo[3]]
}

/// Whether a watchdog is running (the bootloader may have started one; it cannot be stopped).
pub(crate) fn wdt_running() -> bool {
    WDT_REGS.runstatus().read().runstatus()
}

/// How often the idle watchdog feeder runs: a third of the timeout, 1 ms to 1 s.
fn wdt_period_ms() -> u64 {
    let ticks = u64::from(WDT_REGS.crv().read());
    (ticks * 1000 / 32_768 / 3).clamp(1, 1000)
}

/// Feeds a running watchdog while the executor is idle (long operations feed it themselves).
#[embassy_executor::task]
async fn wdt_task(period_ms: u64) -> ! {
    loop {
        kick();
        Timer::after_millis(period_ms).await;
    }
}

/// The running watchdog's timeout in milliseconds (`CRV` counts 32768 Hz ticks).
pub(crate) fn wdt_timeout_ms() -> u32 {
    let ticks = u64::from(WDT_REGS.crv().read());
    u32::try_from(ticks * 1000 / 32_768).unwrap_or(u32::MAX)
}

/// Zeroes what the sessions' sector and READ data passed through, then resets into the UF2
/// bootloader. (The USB driver's own endpoint buffers and the stack are not reachable from here;
/// the next image paints its stack at boot.)
fn scrub_and_reset(
    frames: &mut FrameReceiver,
    out: &mut [u8; MAX_FRAME],
    pkt: &mut [u8; PACKET],
    maint: &mut Maint<Hw>,
) -> ! {
    frames.wipe();
    out.zeroize();
    pkt.zeroize();
    maint.flash_mut().scrub();
    to_bootloader()
}

/// Resets into the UF2 bootloader.
pub(crate) fn to_bootloader() -> ! {
    soc::arm_boot_request(BootRequest::Uf2);
    cortex_m::peripheral::SCB::sys_reset()
}

/// Sends one frame as bulk packets, with a zero-length packet after a last full one so the host
/// sees the end of the transfer.
async fn send<'d, D: embassy_usb::driver::Driver<'d>>(
    tx: &mut Sender<'d, D>,
    frame: &[u8],
) -> Result<(), EndpointError> {
    for chunk in frame.chunks(PACKET) {
        tx.write_packet(chunk).await?;
    }
    if frame.len().is_multiple_of(PACKET) && !frame.is_empty() {
        tx.write_packet(&[]).await?;
    }
    Ok(())
}

/// Serves one USB session until the host goes away.
async fn session<'d, D: embassy_usb::driver::Driver<'d>>(
    rx: &mut Receiver<'d, D>,
    tx: &mut Sender<'d, D>,
    control: &mut ControlChanged<'d>,
    maint: &mut Maint<Hw>,
    frames: &mut FrameReceiver,
    out: &mut [u8; MAX_FRAME],
) {
    let mut pkt = [0u8; PACKET];
    frames.clear();
    // Milliseconds without a byte, for the gap and the idle clear.
    let mut quiet_ms = 0;
    loop {
        // Cancel safety: `read_packet` awaits only `wait_data_ready`; the DMA copy that follows
        // is synchronous (embassy-nrf `read_dma`), so dropping the future in this select
        // never loses a packet. `control_changed` and `Timer` hold no data either.
        let n = match select3(
            rx.read_packet(&mut pkt),
            control.control_changed(),
            Timer::after_millis(GAP_MS),
        )
        .await
        {
            Either3::First(Ok(n)) => {
                quiet_ms = 0;
                n
            }
            Either3::First(Err(_)) => return,
            Either3::Second(()) => {
                // The host opens the port at 1200 baud and closes it to ask for the bootloader.
                if rx.line_coding().data_rate() == TOUCH_BAUD {
                    Timer::after_millis(RESET_DELAY_MS).await;
                    scrub_and_reset(frames, out, &mut pkt, maint);
                }
                continue;
            }
            Either3::Third(()) => {
                quiet_ms += GAP_MS;
                // Input after a bad frame is read again from here on.
                frames.gap();
                if quiet_ms >= IDLE_MS {
                    // A half frame from a host that went quiet would swallow the next request.
                    frames.clear();
                    quiet_ms = 0;
                }
                continue;
            }
        };
        let mut left = &pkt[..n];
        while !left.is_empty() {
            let took = frames.push(left);
            left = &left[took..];
            let mut progressed = took > 0;
            while let Some(next) = frames.next_request() {
                progressed = true;
                let (len, after) = match next {
                    Ok(req) => maint.handle(&req, out),
                    Err(DecodeError::UnknownCmd { seq }) => (
                        Maint::<Hw>::refuse(seq, Status::BadCmd, out),
                        After::Nothing,
                    ),
                    // Garbage, a bad CRC or an oversize length: dropped, the host retries.
                    Err(_) => continue,
                };
                if send(tx, &out[..len]).await.is_err() {
                    return;
                }
                if after == After::Bootloader {
                    Timer::after_millis(RESET_DELAY_MS).await;
                    scrub_and_reset(frames, out, &mut pkt, maint);
                }
            }
            if !progressed {
                // Cannot happen (a frame always fits the buffer); never spin if it does.
                frames.clear();
                break;
            }
        }
    }
}

/// The USB device and the protocol, forever.
#[embassy_executor::task]
async fn usb_task(usbd: Peri<'static, embassy_nrf::peripherals::USBD>, info: Info, hw: Hw) -> ! {
    static VBUS: StaticCell<SoftwareVbusDetect> = StaticCell::new();
    static CONFIG_DESC: StaticCell<[u8; 256]> = StaticCell::new();
    static BOS_DESC: StaticCell<[u8; 64]> = StaticCell::new();
    static CONTROL_BUF: StaticCell<[u8; 64]> = StaticCell::new();
    static MSOS_DESC: StaticCell<[u8; 0]> = StaticCell::new();
    static CDC_STATE: StaticCell<State<'static>> = StaticCell::new();
    static FRAMES: StaticCell<FrameReceiver> = StaticCell::new();
    static OUT: StaticCell<[u8; MAX_FRAME]> = StaticCell::new();

    // The cable is the only power source in use and the HFXO is needed by the USB peripheral:
    // no VBUS interrupt (MPSL's clock handler is not running), the state is assumed present.
    let vbus: &'static SoftwareVbusDetect = VBUS.init(SoftwareVbusDetect::new(true, true));
    pac::CLOCK.tasks_hfclkstart().write_value(1);
    while pac::CLOCK.events_hfclkstarted().read() == 0 {}
    let driver = UsbDriverHal::new(usbd, Irqs, vbus);

    let mut cfg = embassy_usb::Config::new(crate::chip::wired::USB_VID, USB_PID);
    cfg.manufacturer = Some("EmberMesh");
    cfg.product = Some(PRODUCT);
    cfg.serial_number = Some(crate::chip::wired::usb_serial());
    cfg.max_power = 100;
    cfg.max_packet_size_0 = PACKET as u8;
    let mut builder = embassy_usb::Builder::new(
        driver,
        cfg,
        CONFIG_DESC.init([0; 256]),
        BOS_DESC.init([0; 64]),
        MSOS_DESC.init([]),
        CONTROL_BUF.init([0; 64]),
    );
    let cdc = CdcAcmClass::new(&mut builder, CDC_STATE.init(State::new()), PACKET as u16);
    let mut device = builder.build();
    let (mut tx, mut rx, mut control) = cdc.split_with_control();

    let mut maint = Maint::new(hw, info);
    let frames = FRAMES.init(FrameReceiver::new());
    let out = OUT.init([0; MAX_FRAME]);
    let serve = async {
        loop {
            rx.wait_connection().await;
            session(&mut rx, &mut tx, &mut control, &mut maint, frames, out).await;
        }
    };
    join(device.run(), serve).await;
    // Both futures never complete.
    to_bootloader()
}

/// Brings the hardware up and serves the protocol. Never returns.
///
/// `B` picks the board: its pins are parked first (as in every image), the QSPI pins come from
/// it, and its name is reported by INFO. Nothing else of the board is touched.
pub fn run<B: BoardDef>() -> ! {
    let p = embassy_nrf::init(crate::chip::irq::hal_config(&B::SPEC));
    crate::chip::irq::init_priorities();
    // The flash read-back must come from the flash, not from the instruction cache.
    pac::NVMC.icachecnf().write(|w| w.set_cacheen(false));
    let (board, parts) = B::take(p);

    let wdt_on = wdt_running();
    let ext = open_ext(parts.ext);
    let wdt_ms = if wdt_on { wdt_timeout_ms() } else { 0 };
    let mut flags = if wdt_on { FLAG_WDT_RUNNING } else { 0 };
    if wdt_on && wdt_ms < MIN_WDT_MS {
        flags |= FLAG_WRITE_DISABLED;
    }
    let jedec = ext.as_ref().map_or([0; 3], ext_jedec);
    let mut info = Info::new(flags, device_id(), jedec, B::SPEC.name)
        .with_wdt_ms(wdt_ms)
        .with_region(RegionInfo {
            region: Region::Bond,
            base: BOND_START,
            len: BOND_LEN,
        })
        .with_region(RegionInfo {
            region: Region::Lfs,
            base: LFS_START,
            len: LFS_LEN,
        });
    if ext.is_some() {
        info = info.with_region(RegionInfo {
            region: Region::Ext,
            base: 0,
            len: EXT_LEN,
        });
    }
    let hw = Hw {
        nvmc: crate::chip::raw_flash(parts.flash),
        ext,
    };
    let usbd = parts.wired.usbd;
    let period = wdt_on.then(wdt_period_ms);

    static EXECUTOR: StaticCell<Executor> = StaticCell::new();
    EXECUTOR.init(Executor::new()).run(|spawner: Spawner| {
        if let Some(ms) = period {
            match wdt_task(ms) {
                Ok(t) => spawner.spawn(t),
                Err(_) => to_bootloader(),
            }
        }
        match usb_task(usbd, info, hw) {
            Ok(t) => spawner.spawn(t),
            Err(_) => to_bootloader(),
        }
        // The board's parked pins stay driven for as long as the image runs.
        core::mem::forget(board);
    })
}

#[cfg(feature = "qspi")]
fn ext_jedec(e: &ExtStore) -> [u8; 3] {
    e.jedec_id()
}

#[cfg(not(feature = "qspi"))]
fn ext_jedec(e: &ExtStore) -> [u8; 3] {
    match *e {}
}
