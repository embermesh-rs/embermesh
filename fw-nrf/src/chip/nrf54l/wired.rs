//! The wired link of the nRF54L15: UARTE20 (SERIAL20) through the XIAO's SAMD11 USB-serial
//! bridge, 115200 8N1, no flow control, into `em_app::link::serial_run`.
//!
//! The servers' console and the KISS modem run on it from boot. The companion runs it only with
//! feature `uart-companion` (on in dev/HIL images, off in release: ZephCore parity); without
//! it the companion leaves UARTE20 unconfigured and its pins disconnected. The fault console
//! always gets it. There is no DTR, so the traffic itself changes the session between an
//! app's frames and typed text (`UsbDemux::without_dtr`), and the line cannot NAK:
//! while the app's queues and the 1024-byte RX ring are full, further bytes are dropped and
//! counted by the driver, and a hardware overrun is counted too (vendored embassy-nrf patch 2:
//! upstream panics on both).
//!
//! embassy-nrf's nRF54L `BufferedUarte` (its v2 driver) counts RX bytes in the UARTE itself, so,
//! unlike the nRF52 driver, it takes no TIMER or PPI channels.

use em_app::link::{UsbMode, serial_run};
use embassy_executor::Spawner;
use embassy_nrf::Peri;
use embassy_nrf::buffered_uarte::{BufferedUarte, BufferedUarteRx, BufferedUarteTx};
use embassy_nrf::gpio::AnyPin;
use embassy_nrf::peripherals::SERIAL20;
use embassy_nrf::uarte::{Baudrate, Config, Parity};
use log::{error, info};
use nrf_sdc::mpsl::MultiprotocolServiceLayer;
use static_cell::ConstStaticCell;

use super::irq::Irqs;
use crate::{LOG, RoleKind, USB, usb_mode};

/// Size of the RX ring and of the TX ring.
pub const RING_BYTES: usize = 1024;

/// The peripherals of the wired link.
pub struct WiredParts {
    /// UARTE20.
    pub uarte: Peri<'static, SERIAL20>,
    /// RX (P1.08 on the XIAO: the bridge's TX).
    pub rx: Peri<'static, AnyPin>,
    /// TX (P1.09 on the XIAO: the bridge's RX).
    pub tx: Peri<'static, AnyPin>,
}

impl core::fmt::Debug for WiredParts {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("WiredParts")
            .field("uarte", &self.uarte)
            .finish_non_exhaustive()
    }
}

/// Whether `kind` runs the wired link outside the fault console.
fn wired_in_role(kind: RoleKind) -> bool {
    kind != RoleKind::Companion || cfg!(feature = "uart-companion")
}

/// The UART link task. Never returns.
#[embassy_executor::task]
async fn uart_task(
    rx: BufferedUarteRx<'static, SERIAL20>,
    tx: BufferedUarteTx<'static, SERIAL20>,
    mode: UsbMode,
) -> ! {
    serial_run::<true, _, _>(rx, tx, mode, &USB, &LOG).await
}

/// Configures UARTE20 and spawns the link in `mode`. Call once.
fn spawn_uart(spawner: Spawner, p: WiredParts, mode: UsbMode) {
    static RX: ConstStaticCell<[u8; RING_BYTES]> = ConstStaticCell::new([0; RING_BYTES]);
    static TX: ConstStaticCell<[u8; RING_BYTES]> = ConstStaticCell::new([0; RING_BYTES]);
    let mut cfg = Config::default();
    cfg.baudrate = Baudrate::Baud115200;
    cfg.parity = Parity::Excluded;
    let uart = BufferedUarte::new(p.uarte, p.rx, p.tx, Irqs, cfg, RX.take(), TX.take());
    let (rx, tx) = uart.split();
    match uart_task(rx, tx, mode) {
        Ok(token) => spawner.spawn(token),
        Err(e) => error!("cannot spawn uart: {e:?}"),
    }
}

/// Starts the UART link in the mode of `kind` (the companion only with `uart-companion`). MPSL is
/// running; nothing here needs it (the HFINT clock is used: holding the HFXO is the
/// fallback if hardware tests show UART errors).
pub fn start(
    spawner: Spawner,
    p: WiredParts,
    _mpsl: &'static MultiprotocolServiceLayer<'static>,
    kind: RoleKind,
) {
    if wired_in_role(kind) {
        spawn_uart(spawner, p, usb_mode(kind));
    } else {
        // Unconfigured: the pins stay disconnected inputs (their reset state).
        info!("uart: off in this companion build (feature uart-companion)");
    }
}

/// Starts the UART link for the fault console when MPSL is not running: Console mode for every
/// role, so the console is reachable over the cable.
pub fn start_degraded(spawner: Spawner, p: WiredParts, _kind: RoleKind) {
    spawn_uart(spawner, p, UsbMode::Console);
}
