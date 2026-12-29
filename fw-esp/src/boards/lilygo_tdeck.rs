//! LilyGo T-Deck (ESP32-S3, SX1262, ST7789 320x240 display, I2C keyboard, trackball; 16 MB flash,
//! 8 MB PSRAM). Feature `tdeck-ui` only: the display shares SPI2 with the radio.
//!
//! Values from LilyGo's T-Deck examples (`utilities.h`), upstream MeshCore's
//! `variants/lilygo_tdeck` and ZephCore's `t_deck_procpu.dts`:
//!
//! | function | GPIO |
//! |---|---|
//! | peripheral power (keyboard, trackball, I2C, SPI2 devices) | 10, active high |
//! | SPI2 (radio 8 MHz, display 40 MHz, SD card 20 MHz) | SCK 40, MOSI 41, MISO 38 (pulled up) |
//! | LoRa NSS / NRESET / BUSY / DIO1 | 9 / 17 / 13 / 45 (no RXEN: DIO2 drives the RF switch) |
//! | display CS / DC / backlight | 12 / 11 / 42 (no reset line: SWRESET) |
//! | SD card CS | 39, driven high from the start (`chip::shared_spi::SdSpi`) |
//! | keyboard (ESP32-C3, I2C 0x55) | I2C0: SDA 18, SCL 8 |
//! | trackball up / down / left / right / click | 3 / 15 / 1 / 2 / 0 (active low) |
//! | touch INT | 16, an input for the GT911 driver (`tdeck::touch`; polled, INT only logged) |
//! | battery | GPIO4 = ADC1 channel 3, 100k/100k divider (`tdeck::battery`; ADC1 is borrowed from the entropy source per reading); no charge-status line |
//! | GPS (a fitted NMEA module) | UART1: TX 43 (to the module's RX), RX 44 (from its TX); no enable or reset line (`tdeck::gps`) |
//! | loudspeaker amplifier | I2S0: WS 5, data 6, BCK 7 (`tdeck::sound`, in the images with Lua apps; low in silence) |
//!
//! The power rail, the SD card's and the display's chip selects are driven before anything else
//! and their drivers kept; the radio's NSS goes high when the shared bus is set up, before any
//! traffic on it. The radio, the display and the keyboard are used only 600 ms later
//! (`tdeck::POWER_SETTLE_MS`); in the SD test build the SD card is put into SPI mode then,
//! before the radio's first command (`chip::shared_spi::sd_wake`).
//! No deep-sleep wake source (the trackball click is GPIO0, a strapping pin): a power-off sleeps
//! until reset, with the peripheral rail and the backlight off.

use em_radio::{LoraChipKind, LoraHwCaps, PaMode, Tcxo};
use embermesh::ext::battery_curve::OCV_GENERIC;
use esp_hal::gpio::{Input, InputConfig, Level, Output, OutputConfig};
use heapless::Vec;

use crate::board::{
    BoardDef, BoardParts, BoardSpec, Leds, LoraPins, PsramKind, WiredKind, set_leds_active_high,
};
use crate::chip::{ChipParts, chip_parts, shared_spi};
use crate::pure::board_hw::TDECK_NAMES;
use crate::pure::partition::{LILYGO_TDECK_BONDS, LILYGO_TDECK_LFS, LILYGO_TDECK_OTA};
use crate::tdeck::{self, TdeckHw};

/// The LilyGo T-Deck.
#[derive(Debug)]
pub struct LilygoTdeck;

/// The peripheral power rail.
const POWER_GPIO: u8 = 10;
/// The display backlight.
const BACKLIGHT_GPIO: u8 = 42;

/// The board's description.
pub const SPEC: BoardSpec = BoardSpec {
    name: "lilygo_tdeck",
    board_name: embermesh::ota_image::BOARD_LILYGO_TDECK,
    // Upstream MeshCore `TDeckBoard::getManufacturerName`.
    manufacturer: "LilyGo T-Deck",
    lora: LoraHwCaps {
        chip: LoraChipKind::Sx1262,
        tcxo: Some(Tcxo {
            mv: 1800,
            startup_us: 5000,
        }),
        dio2_rf_switch: true,
        rx_tx_enable_pins: false,
        max_power_dbm: 22,
        regulator_dcdc: true,
        pa_mode: PaMode::Table,
    },
    radio_led: false,
    hb_led: false,
    leds_active_high: true,
    battery_full_mv: OCV_GENERIC[0],
    wake_button: None,
    flash_size: 0x100_0000,
    bonds: LILYGO_TDECK_BONDS,
    lfs: LILYGO_TDECK_LFS,
    ota: Some(LILYGO_TDECK_OTA),
    lora_nreset: 17,
    // The keyboard, trackball and bus devices lose power, and the backlight goes dark.
    off_pins: &[(POWER_GPIO, Level::Low), (BACKLIGHT_GPIO, Level::Low)],
    default_tx_dbm: None,
    rx_boost_default: true,
    // 8 MB octal PSRAM.
    psram: PsramKind::Octal8M,
    wired: WiredKind::UsbJtag,
    // `embermesh-tdeck-companion`: the RAK3112 has the same partition table.
    marker: Some(&TDECK_NAMES),
    efuse_guard: false,
    battery: None,
    fan: None,
};

impl BoardDef for LilygoTdeck {
    const SPEC: BoardSpec = SPEC;

    fn take(p: esp_hal::peripherals::Peripherals) -> (BoardParts, ChipParts) {
        set_leds_active_high(SPEC.leds_active_high);
        // Power first, then every chip select on SPI2 high and MISO pulled up, so no device
        // drives the shared lines while the rail comes up.
        let power = Output::new(p.GPIO10, Level::High, OutputConfig::default());
        let parked = Vec::new();
        // The SD card's chip select: driven high from here; the shared bus keeps the driver for
        // the card's user (`shared_spi::SdSpi`).
        shared_spi::provide_sd_cs(Output::new(p.GPIO39, Level::High, OutputConfig::default()));
        // The display's chip select: driven high from here for the whole run (the display task
        // takes the driver over). The radio's NSS and the MISO pull-up are set where the shared
        // bus is set up (`chip::shared_spi::init`, at the radio's build), before any SPI traffic.
        let tft_cs = Output::new(p.GPIO12, Level::High, OutputConfig::default());
        let backlight = Output::new(p.GPIO42, Level::Low, OutputConfig::default());
        let touch_int = Input::new(p.GPIO16, InputConfig::default());
        // The battery divider's pad: analog from here on, read by the battery task.
        tdeck::battery::provide_pin(p.GPIO4);
        // The GPS module's UART, for the GPS task (started after the role boots).
        tdeck::gps::provide(tdeck::gps::GpsHw {
            uart: p.UART1,
            tx: p.GPIO43.into(),
            rx: p.GPIO44.into(),
        });
        // The loudspeaker, for the sound task (`tdeck::start`).
        #[cfg(feature = "lua-apps")]
        tdeck::sound::provide(tdeck::sound::SoundHw {
            i2s: p.I2S0,
            dma: p.DMA_CH1,
            ws: p.GPIO5.into(),
            data: p.GPIO6.into(),
            bck: p.GPIO7.into(),
        });
        tdeck::provide_hw(TdeckHw {
            power,
            backlight,
            touch_int,
            tft_cs,
            tft_dc: p.GPIO11.into(),
            i2c: p.I2C0,
            sda: p.GPIO18.into(),
            scl: p.GPIO8.into(),
            ball_up: p.GPIO3.into(),
            ball_down: p.GPIO15.into(),
            ball_left: p.GPIO1.into(),
            ball_right: p.GPIO2.into(),
            click: p.GPIO0.into(),
        });
        let lora = LoraPins {
            spi: p.SPI2,
            sck: p.GPIO40.into(),
            miso: p.GPIO38.into(),
            mosi: p.GPIO41.into(),
            nss: p.GPIO9.into(),
            reset: p.GPIO17.into(),
            busy: p.GPIO13.into(),
            dio1: p.GPIO45.into(),
            rx_en: None,
            tx_en: None,
            lna_bypass: None,
        };
        let board = BoardParts {
            spec: &SPEC,
            lora,
            leds: Leds {
                heartbeat: None,
                radio: None,
            },
            wake: None,
            parked,
            uart0_pins: None,
            off_pin: None,
            battery: None,
            #[cfg(feature = "pa-fan")]
            fan: None,
        };
        (board, chip_parts!(p))
    }
}
