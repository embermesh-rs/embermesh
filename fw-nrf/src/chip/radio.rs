//! The LoRa radio: SPI and pins to an `Sx126x`, the `RadioService` on the radio executor and the
//! `RadioPort` the mesh task uses (P4-DESIGN section 2 and Data flow step 10 and 12).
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
use embassy_nrf::gpio::{Input, Level, Output, OutputDrive, Pull};
use embassy_nrf::spim::{self, Spim};
use embassy_time::Delay;

use super::irq::Irqs;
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

/// The RX queue and TX frame: all zero, so `.bss`, not the flash initialiser image.
static RADIO_BUFS: RadioBufs = RadioBufs::new();

/// The configuration the radio comes up with before the role applies its prefs: upstream
/// MeshCore's defaults (869.618 MHz, BW 62.5 kHz, SF8, CR 4/5, 22 dBm, private sync word 0x12).
/// The role boots before the radio service starts, so this is only ever applied if the role's
/// own settings are refused.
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
    let mut cfg = spim::Config::default();
    cfg.frequency = spim::Frequency::M8;
    let bus = Spim::new(pins.spi, Irqs, pins.sck, pins.miso, pins.mosi, cfg);
    let nss = Output::new(pins.nss, Level::High, OutputDrive::Standard);
    let chip_pins = Sx126xPins {
        busy: Input::new(pins.busy, Pull::None),
        dio1: Input::new(pins.dio1, Pull::Down),
        reset: Output::new(pins.reset, Level::High, OutputDrive::Standard),
        rx_en: pins
            .rx_en
            .map(|p| Output::new(p, Level::Low, OutputDrive::Standard)),
        tx_en: None::<NoPin>,
    };
    let chip: BoardChip = Sx126x::new(
        ExclusiveSpi::new(bus, nss),
        chip_pins,
        Delay,
        LoraChipKind::Sx1262,
    );
    radio_split(chip, hw, default_modem(), &RADIO_SHARED)
}

/// Runs the radio service on the radio executor: probe, init, configure, then serve DIO1 and the
/// port's requests forever.
#[embassy_executor::task]
pub async fn radio_task(service: RadioService<BoardChip>) -> ! {
    service.run().await
}
