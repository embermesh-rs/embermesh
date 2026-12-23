//! The LoRa radio: SPI and pins to the board's chip driver, the `RadioService` on the radio
//! executor and the `RadioPort` the mesh task uses.
//!
//! Embassy tasks cannot be generic, so the chip is one concrete [`BoardChip`] per image: an
//! `Sx126x` (`rx_en`, `tx_en` and `lna_bypass`: `Option<Output>`), an `Lr2021` with feature `lr2021`, or an `Lr1110` with feature `lr1110`. The
//! radio service never touches storage or the RNG.

use em_app::MESH;
#[cfg(feature = "lr1110")]
use em_radio::lr1110::{Lr1110, Lr1110Pins};
#[cfg(feature = "lr2021")]
use em_radio::lr2021::{Lr2021, Lr2021Pins};
#[cfg(not(any(feature = "lr2021", feature = "lr1110")))]
use em_radio::sx126x::{Sx126x, Sx126xPins};
use em_radio::timing::preamble_len_for_sf;
use em_radio::{ModemConfig, RadioBufs, RadioPort, RadioService, RadioShared, radio_split};
use embassy_nrf::Peri;
use embassy_nrf::gpio::{AnyPin, Input, Level, Output, OutputDrive, Pull};
use embassy_nrf::spim;
use embassy_time::Delay;

use super::spi::ExclusiveSpi;
use crate::board::{BoardSpec, LoraPins};
use crate::pure::radio_limits::default_tx_power_dbm;

/// The SX126x as wired on every SX126x board: NSS through the SPI device, RXEN and TXEN optional
/// (without a TXEN the TX side of the RF switch follows DIO2; the T-Echo Lite has both), and an
/// optional FEM receive-path select, which shares the TXEN pin type (the Heltec T096's CTX line).
#[cfg(not(any(feature = "lr2021", feature = "lr1110")))]
pub type BoardChip = Sx126x<
    ExclusiveSpi,
    Input<'static>,
    Input<'static>,
    Output<'static>,
    Output<'static>,
    Output<'static>,
    Delay,
>;

/// The LR2021: NSS through the SPI device, BUSY and the IRQ line as inputs, NRESET. The RF
/// switch, if any, is on the chip's own DIOs.
#[cfg(feature = "lr2021")]
pub type BoardChip = Lr2021<ExclusiveSpi, Input<'static>, Input<'static>, Output<'static>, Delay>;

/// The LR1110: NSS through the SPI device, BUSY and the IRQ line (DIO9) as inputs, NRESET. The RF
/// switch is on the chip's own DIOs.
#[cfg(feature = "lr1110")]
pub type BoardChip = Lr1110<ExclusiveSpi, Input<'static>, Input<'static>, Output<'static>, Delay>;

/// State shared between the radio service, the port and the control handle. The mesh task's
/// signals are woken by the radio events.
pub static RADIO_SHARED: RadioShared = RadioShared::new(&MESH, &RADIO_BUFS);

/// The RX queue and TX frame: all zero, so `.bss`, not the flash initialiser image.
static RADIO_BUFS: RadioBufs = RadioBufs::new();

/// What the port estimates airtimes with before the role's settings are applied, and the
/// configuration the bring-up images ask for: upstream MeshCore's defaults (869.618 MHz,
/// BW 62.5 kHz, SF8, CR 4/5, private sync word 0x12) at the
/// board's default power ([`default_tx_power_dbm`]: 22 dBm unless the board sets less, never above
/// its cap). The radio service never applies it by itself.
pub fn default_modem(spec: &BoardSpec) -> ModemConfig {
    let hw = &spec.lora;
    ModemConfig {
        freq_hz: 869_618_000,
        bw_hz: 62_500,
        sf: 8,
        cr: 5,
        tx_power_dbm: default_tx_power_dbm(spec.default_tx_dbm, hw.max_power_dbm),
        sync_word: 0x12,
        preamble_len: preamble_len_for_sf(8),
    }
}

/// Builds the chip from the board's pins and splits it into the service (for the radio executor)
/// and the port (for the mesh task). Touches nothing on the chip: the service probes it.
pub fn build(pins: LoraPins, spec: &'static BoardSpec) -> (RadioService<BoardChip>, RadioPort) {
    radio_split(
        build_chip(pins, spec),
        spec.lora,
        default_modem(spec),
        &RADIO_SHARED,
    )
}

/// The SPI bus and its chip select: 8 MHz (the LR2021's maximum and SPIM22's), mode 0, and 0x00
/// clocked out on over-read (the LR2021's NOP; the SX126x ignores it).
fn spi_bus(
    spi: crate::chip::LoraSpi,
    sck: Peri<'static, AnyPin>,
    miso: Peri<'static, AnyPin>,
    mosi: Peri<'static, AnyPin>,
    nss: Peri<'static, AnyPin>,
) -> ExclusiveSpi {
    let mut cfg = spim::Config::default();
    cfg.frequency = spim::Frequency::M8;
    cfg.orc = 0x00;
    let bus = spi.into_spim(sck, miso, mosi, cfg);
    let nss = Output::new(nss, Level::High, OutputDrive::Standard);
    ExclusiveSpi::new(bus, nss)
}

/// Builds the SX126x driver from the board's pins without touching the chip. [`build`] wraps
/// it; a bring-up image can use it to drive the chip without the service.
#[cfg(not(any(feature = "lr2021", feature = "lr1110")))]
pub fn build_chip(pins: LoraPins, spec: &'static BoardSpec) -> BoardChip {
    let chip_pins = Sx126xPins {
        busy: Input::new(pins.busy, Pull::None),
        dio1: Input::new(pins.dio1, Pull::Down),
        reset: Output::new(pins.reset, Level::High, OutputDrive::Standard),
        rx_en: pins
            .rx_en
            .map(|p| Output::new(p, Level::Low, OutputDrive::Standard)),
        tx_en: pins.tx_en,
        lna_bypass: pins.lna_bypass,
    };
    Sx126x::new(
        spi_bus(pins.spi, pins.sck, pins.miso, pins.mosi, pins.nss),
        chip_pins,
        Delay,
        spec.lora.chip,
    )
}

/// Builds the LR2021 driver from the board's pins without touching the chip. [`build`] wraps
/// it; the LR2021 bring-up image drives the chip with it directly.
///
/// # Panics
///
/// If the board declares no LR2021 wiring (`BoardSpec::lr2021` is `None`): an SX126x board built
/// with feature `lr2021`, which is a build mistake.
#[cfg(feature = "lr2021")]
pub fn build_chip(pins: LoraPins, spec: &'static BoardSpec) -> BoardChip {
    let board = spec.lr2021.expect("board declares no LR2021 wiring");
    // The LR2021 switches RF from its own DIOs: a board's `rx_en` is `None` and is not used.
    let chip_pins = Lr2021Pins {
        busy: Input::new(pins.busy, Pull::None),
        irq: Input::new(pins.dio1, Pull::Down),
        reset: Output::new(pins.reset, Level::High, OutputDrive::Standard),
    };
    Lr2021::new(
        spi_bus(pins.spi, pins.sck, pins.miso, pins.mosi, pins.nss),
        chip_pins,
        Delay,
        board,
    )
}

/// Builds the LR1110 driver from the board's pins without touching the chip. [`build`] wraps
/// it; a bring-up image can use it to drive the chip without the service.
///
/// # Panics
///
/// If the board declares no LR1110 wiring (`BoardSpec::lr1110` is `None`): a board of another
/// radio built with feature `lr1110`, which is a build mistake.
#[cfg(feature = "lr1110")]
pub fn build_chip(pins: LoraPins, spec: &'static BoardSpec) -> BoardChip {
    let board = spec.lr1110.expect("board declares no LR1110 wiring");
    // The LR1110 switches RF from its own DIOs: a board's `rx_en` is `None` and is not used.
    let chip_pins = Lr1110Pins {
        busy: Input::new(pins.busy, Pull::None),
        irq: Input::new(pins.dio1, Pull::Down),
        reset: Output::new(pins.reset, Level::High, OutputDrive::Standard),
    };
    Lr1110::new(
        spi_bus(pins.spi, pins.sck, pins.miso, pins.mosi, pins.nss),
        chip_pins,
        Delay,
        board,
    )
}

/// Runs the radio service on the radio executor: probe, init, configure, then serve the IRQ line
/// and the port's requests forever.
#[embassy_executor::task]
pub async fn radio_task(service: RadioService<BoardChip>) -> ! {
    service.run().await
}
