//! The RS-232 bridge's UART (feature `rs232-bridge`): UART1 on GPIO43 (TX) and GPIO44 (RX), the
//! pins of the XIAO ESP32-S3's D6 and D7 and the RAK3112's WisBlock UART.
//!
//! [`bridge_uart_task`] waits for the bridge's config, opens the UART at `bridge.baud`, runs the
//! transport until the next config, closes the UART and repeats; a stop request leaves it closed.
//! It runs on the radio executor, which a busy main executor cannot hold up. A receive FIFO
//! overflow (bytes lost) is a read error, counted by `em_app::bridge::serial_run` as an I/O error;
//! the deframer then drops the broken frame.
//!
//! GPIO43 is also the chip's default UART0 TX, so the ROM and the second-stage bootloader print
//! their boot log on it before this firmware takes the pin. The other side's deframer skips it
//! (it is not a frame), as upstream MeshCore's does on the same pins.

use em_app::bridge::{BRIDGE, BridgeLinkCfg, serial_run};
use esp_hal::gpio::{AnyPin, Input, InputConfig, Pull};
use esp_hal::peripherals::UART1;
use esp_hal::uart::{Config, RxConfig, Uart};
use log::{error, info};

/// The receive FIFO level (of 128 bytes) that wakes the task: low, so the task drains it long
/// before it overflows (esp-hal's default, 120, leaves 8 bytes, under a millisecond at 115200).
const RX_WAKE_LEVEL: u16 = 32;

/// What a board gives the bridge task.
pub struct BridgeUartHw {
    /// UART1.
    pub uart: UART1<'static>,
    /// The node's TX line (the other side's RX).
    pub tx: AnyPin<'static>,
    /// The node's RX line (the other side's TX).
    pub rx: AnyPin<'static>,
}

impl core::fmt::Debug for BridgeUartHw {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("BridgeUartHw").finish_non_exhaustive()
    }
}

/// Runs the UART for the bridge's config requests ([`BRIDGE`]). Never returns.
#[embassy_executor::task]
pub async fn bridge_uart_task(mut hw: BridgeUartHw) -> ! {
    let mut next = BRIDGE.wait_cfg().await;
    loop {
        let Some(cfg) = next else {
            info!("bridge: rs232 stopped");
            next = BRIDGE.wait_cfg().await;
            continue;
        };
        next = run_once(&mut hw, &cfg).await;
    }
}

/// Opens the UART at `cfg.baud`, runs the transport until the next config request and closes the
/// UART again; that request. A UART that cannot be set up leaves the bridge stopped until then.
async fn run_once(hw: &mut BridgeUartHw, cfg: &BridgeLinkCfg) -> Option<BridgeLinkCfg> {
    let uart = match Uart::new(
        hw.uart.reborrow(),
        Config::default()
            .with_baudrate(cfg.baud)
            .with_rx(RxConfig::default().with_fifo_full_threshold(RX_WAKE_LEVEL)),
    ) {
        Ok(u) => u,
        Err(e) => {
            error!("bridge: rs232 at {} baud refused: {e:?}", cfg.baud);
            return BRIDGE.wait_cfg().await;
        }
    };
    // Idle high when nothing is connected, so a loose line does not read as noise.
    let rx = Input::new(hw.rx.reborrow(), InputConfig::default().with_pull(Pull::Up));
    let uart = uart.with_tx(hw.tx.reborrow()).with_rx(rx).into_async();
    info!("bridge: rs232 up at {} baud", cfg.baud);
    let (rx, tx) = uart.split();
    serial_run(rx, tx, &BRIDGE, super::wake_mesh).await
}
