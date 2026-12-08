//! The LoRa radio: SPI2 and pins to an `Sx126x`, the `RadioService` on the radio's interrupt
//! executor and the `RadioPort` the mesh task uses.
//!
//! Embassy tasks cannot be generic, so the chip is one concrete [`BoardChip`] for both boards
//! (`rx_en: Option<Output>`). The radio service never touches storage or the RNG.

use em_app::MESH;
use em_radio::sx126x::{NoPin, Sx126x, Sx126xPins};
use em_radio::timing::preamble_len_for_sf;
use em_radio::{
    LoraChipKind, LoraHwCaps, ModemConfig, RadioBufs, RadioPort, RadioService, RadioShared,
    radio_split,
};
use embassy_executor::SendSpawner;
use embassy_time::Delay;
use esp_hal::gpio::{Input, InputConfig, Level, Output, OutputConfig, Pull};
use esp_hal::interrupt::Priority;
use esp_hal::peripherals::FROM_CPU_INTR1;
use esp_hal::spi::master::{Config as SpiConfig, Spi};
use esp_hal::time::Rate;
use esp_rtos::embassy::InterruptExecutor;
use static_cell::StaticCell;

use super::spi::ExclusiveSpi;
use crate::board::LoraPins;

/// The SX126x as wired on both boards: NSS through the SPI device, RXEN optional, no TXEN (the TX
/// side of the RF switch follows DIO2).
pub type BoardChip = Sx126x<
    ExclusiveSpi,
    Input<'static>,
    Input<'static>,
    Output<'static>,
    Output<'static>,
    NoPin,
    Delay,
>;

/// State shared between the radio service, the port and the control handle. The mesh task's
/// signals are woken by the radio events.
pub static RADIO_SHARED: RadioShared = RadioShared::new(&MESH, &RADIO_BUFS);

/// The RX queue and TX frame.
static RADIO_BUFS: RadioBufs = RadioBufs::new();

/// The configuration the radio comes up with before the role applies its prefs: upstream
/// MeshCore's defaults. The role boots before the radio service starts, so this is only ever
/// applied if the role's own settings are refused.
pub fn default_modem() -> ModemConfig {
    ModemConfig {
        freq_hz: 869_618_000,
        bw_hz: 62_500,
        sf: 8,
        cr: 5,
        tx_power_dbm: 22,
        sync_word: 0x12,
        preamble_len: preamble_len_for_sf(8),
    }
}

/// Builds the chip from the board's pins and splits it into the service (for the radio executor)
/// and the port (for the mesh task). Touches nothing on the chip: the service probes it.
pub fn build(pins: LoraPins, hw: LoraHwCaps) -> (RadioService<BoardChip>, RadioPort) {
    radio_split(build_chip(pins), hw, default_modem(), &RADIO_SHARED)
}

/// Builds the driver from the board's pins without touching the chip. [`build`] wraps it; a
/// bring-up image uses it to probe the chip before handing it to [`radio_split`].
pub fn build_chip(pins: LoraPins) -> BoardChip {
    let cfg = SpiConfig::default().with_frequency(Rate::from_mhz(8));
    let bus = match Spi::new(pins.spi, cfg) {
        Ok(s) => s,
        // 8 MHz mode 0 is always a valid configuration for SPI2.
        Err(e) => panic!("SPI2 rejected its configuration: {e:?}"),
    }
    .with_sck(pins.sck)
    .with_mosi(pins.mosi)
    .with_miso(pins.miso);
    let nss = Output::new(pins.nss, Level::High, OutputConfig::default());
    let chip_pins = Sx126xPins {
        busy: Input::new(pins.busy, InputConfig::default()),
        dio1: Input::new(pins.dio1, InputConfig::default().with_pull(Pull::Down)),
        reset: Output::new(pins.reset, Level::High, OutputConfig::default()),
        rx_en: pins
            .rx_en
            .map(|p| Output::new(p, Level::Low, OutputConfig::default())),
        tx_en: None::<NoPin>,
        lna_bypass: None,
    };
    Sx126x::new(
        ExclusiveSpi::new(bus, nss),
        chip_pins,
        Delay,
        LoraChipKind::Sx1262,
    )
}

/// Starts the radio's interrupt executor on software interrupt 1 at priority 2 (esp-rtos keeps
/// software interrupt 0 for its scheduler) and returns its spawner.
pub fn start_radio_executor(sw: FROM_CPU_INTR1<'static>) -> SendSpawner {
    static EXECUTOR: StaticCell<InterruptExecutor<1>> = StaticCell::new();
    EXECUTOR
        .init(InterruptExecutor::new(sw))
        .start(Priority::Priority2)
}

/// Runs the radio service on the radio executor: probe, init, configure, then serve DIO1 and the
/// port's requests forever.
#[embassy_executor::task]
pub async fn radio_task(service: RadioService<BoardChip>) -> ! {
    service.run().await
}
