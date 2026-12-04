//! The RS-232 bridge's UART (feature `rs232-bridge`): a 3.3 V TTL UART that carries the
//! repeater's bridge frames (`em_app::bridge::serial_run`).
//!
//! [`bridge_uart_task`] waits for the bridge's config (the role sends it at boot when
//! `bridge.enabled` is on, and again on every change), opens the UART at `bridge.baud` (rounded
//! up to the next standard UARTE rate, as upstream's nRF52 core does), runs the
//! transport until the next config, closes the UART, and repeats; a stop request leaves it closed.
//!
//! The UART is a [`BufferedUarte`] with a 512-byte receive ring filled by the UARTE and its ISR,
//! so a long flash operation on the thread executor does not lose bytes at 115200 baud. While it
//! is open it holds an HFXO claim ([`crate::chip::hfxo`]): the internal oscillator the chip idles
//! on is too far off for the baud rate.
//!
//! Peripherals: UARTE0, TIMER1 and PPI channels 0 and 1 with group 0 (the buffered UART's byte
//! counter), as the GPS driver; the two never go together (`gps` and `rs232-bridge` are refused
//! in one image).

use em_app::bridge::{BRIDGE, BridgeLinkCfg, serial_run};
use embassy_nrf::buffered_uarte::BufferedUarte;
use embassy_nrf::gpio::AnyPin;
use embassy_nrf::peripherals::{PPI_CH0, PPI_CH1, PPI_GROUP0, TIMER1, UARTE0};
use embassy_nrf::{Peri, uarte};
use embermesh::role::MeshEvent;
use log::info;

use super::irq::Irqs;
use crate::chip::hfxo::{self, User};
use crate::pure::uart_baud;

/// The receive ring, bytes (even: the UARTE splits it in two DMA halves). About 44 ms at 115200
/// baud, two full frames.
const RX_BYTES: usize = 512;
/// The transmit buffer, bytes: one full frame (`MAX_SERIAL_FRAME` is 262).
const TX_BYTES: usize = 288;

// The rate table of `pure::uart_baud` holds the HAL's register constants.
const _: () = {
    use uarte::Baudrate as B;
    let hal = [
        B::Baud1200,
        B::Baud2400,
        B::Baud4800,
        B::Baud9600,
        B::Baud14400,
        B::Baud19200,
        B::Baud28800,
        B::Baud31250,
        B::Baud38400,
        B::Baud56000,
        B::Baud57600,
        B::Baud76800,
        B::Baud115200,
        B::Baud230400,
        B::Baud250000,
        B::Baud460800,
        B::Baud921600,
        B::Baud1m,
    ];
    let mut i = 0;
    while i < hal.len() {
        assert!(uart_baud::TABLE[i].1 == hal[i].to_bits());
        i += 1;
    }
};

/// What a board gives the bridge task.
pub struct BridgeUartHw {
    /// UARTE0.
    pub uarte: Peri<'static, UARTE0>,
    /// TIMER1, the buffered UART's byte counter.
    pub timer: Peri<'static, TIMER1>,
    /// PPI channel 0.
    pub ppi_a: Peri<'static, PPI_CH0>,
    /// PPI channel 1.
    pub ppi_b: Peri<'static, PPI_CH1>,
    /// PPI group 0.
    pub ppi_group: Peri<'static, PPI_GROUP0>,
    /// The node's TX line (the other side's RX).
    pub tx: Peri<'static, AnyPin>,
    /// The node's RX line (the other side's TX).
    pub rx: Peri<'static, AnyPin>,
    /// The RX pin as `(port, pin)`, for its pull-up.
    pub rx_raw: (u8, u8),
}

impl core::fmt::Debug for BridgeUartHw {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("BridgeUartHw")
            .field("rx_raw", &self.rx_raw)
            .finish_non_exhaustive()
    }
}

/// Runs the UART for the bridge's config requests ([`BRIDGE`]). Never returns.
#[embassy_executor::task]
pub async fn bridge_uart_task(mut hw: BridgeUartHw) -> ! {
    let mut rx_buf = [0u8; RX_BYTES];
    let mut tx_buf = [0u8; TX_BYTES];
    let mut next = BRIDGE.wait_cfg().await;
    loop {
        let Some(cfg) = next else {
            info!("bridge: rs232 stopped");
            next = BRIDGE.wait_cfg().await;
            continue;
        };
        next = run_once(&mut hw, &cfg, &mut rx_buf, &mut tx_buf).await;
    }
}

/// Opens the UART at `cfg.baud`, runs the transport until the next config request and closes the
/// UART (and releases the crystal) again; that request.
async fn run_once(
    hw: &mut BridgeUartHw,
    cfg: &BridgeLinkCfg,
    rx_buf: &mut [u8; RX_BYTES],
    tx_buf: &mut [u8; TX_BYTES],
) -> Option<BridgeLinkCfg> {
    let _hfxo = hfxo::acquire(User::Bridge).await;
    let (line_baud, reg) = uart_baud::baud_register(cfg.baud);
    let mut uc = uarte::Config::default(); // 8N1, no parity, no flow control
    uc.baudrate = uarte::Baudrate::from_bits(reg);
    let uart = BufferedUarte::new(
        hw.uarte.reborrow(),
        hw.timer.reborrow(),
        hw.ppi_a.reborrow(),
        hw.ppi_b.reborrow(),
        hw.ppi_group.reborrow(),
        hw.rx.reborrow(),
        hw.tx.reborrow(),
        Irqs,
        uc,
        rx_buf,
        tx_buf,
    );
    // The driver configured the RX pin without a pull: idle high when nothing is connected.
    crate::chip::soc::pull_up_raw(hw.rx_raw.0, hw.rx_raw.1);
    if line_baud == cfg.baud {
        info!("bridge: rs232 up at {line_baud} baud");
    } else {
        info!(
            "bridge: rs232 up at {line_baud} baud (bridge.baud {})",
            cfg.baud
        );
    }
    let (rx, tx) = uart.split();
    serial_run(rx, tx, &BRIDGE, || em_app::MESH.raise(MeshEvent::BRIDGE_RX)).await
}
