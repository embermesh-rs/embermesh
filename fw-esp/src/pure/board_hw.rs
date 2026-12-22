//! Board facts that decide what the firmware may drive, as plain values: the PSRAM a board has
//! and the one the chip reports in its eFuse, the wired link, the app descriptor's board marker,
//! the Heltec FEM probe and the default TX power. The board modules (`boards/*`) build their
//! `BoardSpec` from these; the hardware code acts on them.

use crate::pure::battery_adc::{
    AdcCtrl, AdcScale, BatterySpec, CHANNEL_GPIO1, MULTIPLIER_E4_V3_V4, MULTIPLIER_E4_V4R8,
};

/// The PSRAM a board carries, as its spec declares it. It decides how (and whether) the PSRAM is
/// set up at boot: the octal mode drives GPIO33 to GPIO37 as the PSRAM bus, so it must never run
/// on a board where those are other lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PsramKind {
    /// No PSRAM: nothing is set up, the heap is internal only.
    None,
    /// 2 MB quad-SPI PSRAM in the package (ESP32-S3R2).
    Quad2M,
    /// 8 MB octal-SPI PSRAM in the package or on the module (ESP32-S3R8).
    Octal8M,
}

/// The embedded PSRAM the chip reports in eFuse block 1: `PSRAM_CAP` (bits 131 and 132) with
/// `PSRAM_CAP_3` (bit 179) as bit 2, decoded as esptool's `esp32s3.get_psram_cap` and its chip
/// description table do. The interface mode follows the part: Espressif's ESP32-S3 datasheet
/// lists the 2 MB parts (S3R2, S3FH4R2) as quad SPI and the 8 MB and 16 MB parts (S3R8, S3R8V,
/// S3R16V) as octal SPI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmbeddedPsram {
    /// No embedded PSRAM (value 0; for example the ESP32-S3FN8). A module may still carry an
    /// external one, which the eFuse does not record.
    None,
    /// 8 MB, octal (value 1).
    Octal8M,
    /// 2 MB, quad (value 2).
    Quad2M,
    /// 16 MB, octal (value 3).
    Octal16M,
    /// 4 MB (value 4): esptool names the size; no datasheet available here names its mode.
    Mb4,
    /// A value esptool does not name (5 to 7).
    Unknown(u8),
}

impl EmbeddedPsram {
    /// Whether the part's PSRAM is on the octal bus, which takes GPIO33 to GPIO37.
    pub const fn octal(self) -> bool {
        matches!(self, Self::Octal8M | Self::Octal16M)
    }

    /// The text of the boot log line.
    pub const fn label(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Octal8M => "8 MB octal",
            Self::Quad2M => "2 MB quad",
            Self::Octal16M => "16 MB octal",
            Self::Mb4 => "4 MB (mode unknown)",
            Self::Unknown(_) => "unknown",
        }
    }
}

/// Decodes the eFuse fields: `cap` is `PSRAM_CAP` (2 bits, higher bits ignored), `cap_3` is
/// `PSRAM_CAP_3`.
pub const fn decode_psram_cap(cap: u8, cap_3: bool) -> EmbeddedPsram {
    let v = (cap & 0b11) | if cap_3 { 0b100 } else { 0 };
    match v {
        0 => EmbeddedPsram::None,
        1 => EmbeddedPsram::Octal8M,
        2 => EmbeddedPsram::Quad2M,
        3 => EmbeddedPsram::Octal16M,
        4 => EmbeddedPsram::Mb4,
        n => EmbeddedPsram::Unknown(n),
    }
}

/// What the boot does with the chip's eFuse reading on a board with the guard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PsramVerdict {
    /// The chip is the one the board carries.
    Match,
    /// Not the board's chip, but no pin of this image is the other chip's PSRAM bus: boot, with a
    /// warning.
    Mismatch,
    /// Stop before any board pin is taken: this image would drive the PSRAM bus of the chip it
    /// runs on (an image for a board without octal PSRAM on an octal part), or set up an octal
    /// PSRAM that is not there (an octal board's image on another part, where GPIO33 to GPIO37
    /// are other lines), or the reading is one this firmware cannot vouch for.
    Halt,
}

/// The guard's decision for an image built for a board with `board` PSRAM on a chip reporting
/// `chip`. Only a positively known safe pairing boots.
pub const fn psram_verdict(board: PsramKind, chip: EmbeddedPsram) -> PsramVerdict {
    match (board, chip) {
        (PsramKind::Octal8M, EmbeddedPsram::Octal8M)
        | (PsramKind::Quad2M, EmbeddedPsram::Quad2M)
        | (PsramKind::None, EmbeddedPsram::None) => PsramVerdict::Match,
        (PsramKind::None | PsramKind::Quad2M, EmbeddedPsram::None | EmbeddedPsram::Quad2M) => {
            PsramVerdict::Mismatch
        }
        _ => PsramVerdict::Halt,
    }
}

/// How the board's USB connector reaches the chip, so which peripheral carries the wired link
/// (the servers' console, the KISS modem, the companion's serial frames, the fault console).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WiredKind {
    /// The chip's own USB-Serial-JTAG on GPIO19 and GPIO20.
    UsbJtag,
    /// A USB-to-UART bridge (the Heltec V3's CP2102) on UART0, GPIO43 TX and GPIO44 RX.
    Uart0 {
        /// Line rate, baud.
        baud: u32,
    },
}

impl WiredKind {
    /// The UART0 link at the rate the ROM and the second-stage bootloader print at, so a terminal
    /// shows their boot log and the firmware's output without a change of rate.
    pub const UART0_115200: Self = Self::Uart0 { baud: 115_200 };
}

/// The app descriptor's project names of a board whose images carry a board marker:
/// `embermesh-<alias>-<role>`, with the role as `cargo xtask` names it. A flasher reads it from a
/// node to tell boards that share a partition table apart (`em-flashrules`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProjectNames {
    /// `embermesh-<alias>-`: what every name starts with.
    pub prefix: &'static str,
    /// The companion image.
    pub companion: &'static str,
    /// The repeater image.
    pub repeater: &'static str,
    /// The room-server image.
    pub room_server: &'static str,
    /// The sensor image.
    pub sensor: &'static str,
    /// The KISS modem image.
    pub kiss: &'static str,
    /// The observer image.
    pub observer: &'static str,
}

/// The [`ProjectNames`] of the board alias `$alias` (a string literal).
macro_rules! project_names {
    ($alias:literal) => {
        ProjectNames {
            prefix: concat!("embermesh-", $alias, "-"),
            companion: concat!("embermesh-", $alias, "-companion"),
            repeater: concat!("embermesh-", $alias, "-repeater"),
            room_server: concat!("embermesh-", $alias, "-room-server"),
            sensor: concat!("embermesh-", $alias, "-sensor"),
            kiss: concat!("embermesh-", $alias, "-kiss"),
            observer: concat!("embermesh-", $alias, "-observer"),
        }
    };
}

/// The LilyGo T-Deck (only its companion is built).
pub const TDECK_NAMES: ProjectNames = project_names!("tdeck");
/// The Heltec WiFi LoRa 32 V3.
pub const HELTEC_V3_NAMES: ProjectNames = project_names!("hv3");
/// The Heltec WiFi LoRa 32 V4 (V4.2 and V4.3).
pub const HELTEC_V4_NAMES: ProjectNames = project_names!("hv4");
/// The Heltec WiFi LoRa 32 V4-R8.
pub const HELTEC_V4R8_NAMES: ProjectNames = project_names!("hv4r8");
/// The LilyGo T-Beam 1W. Its uplink and bridge images carry the plain role's name (the longest,
/// `embermesh-tbeam1w-room-server-uplink`, would not fit the descriptor's 31 bytes); the marker
/// still names the board, and the OTA package names the node role, which is the same.
pub const TBEAM_1W_NAMES: ProjectNames = project_names!("tbeam1w");
/// The B&Q Station G2. Its uplink and bridge images carry the plain role's name, as the T-Beam
/// 1W's do.
pub const STATION_G2_NAMES: ProjectNames = project_names!("g2");
/// The LilyGo T-Beam Supreme.
pub const TBEAM_SUPREME_NAMES: ProjectNames = project_names!("tbeams3");

/// The LilyGo T-Beam 1W's pins, shared with the host tests (`tbeam_pins`), which check the board
/// module against them.
pub mod tbeam_1w {
    use crate::pure::battery_adc::{
        AdcCtrl, AdcScale, BatterySpec, CHANNEL_GPIO4, MULTIPLIER_E4_TBEAM_1W,
    };

    /// The SX1262's 5 V buck and LDO enable (`LDO_EN`): high while the node runs, low in deep
    /// sleep. Raised [`RADIO_POWER_SETTLE_MS`] before the radio is touched.
    pub const RADIO_POWER_GPIO: u8 = 40;
    /// The radio module's LNA control (`CTL`, the driver's RXEN): high while receiving, low
    /// while transmitting and asleep.
    pub const RXEN_GPIO: u8 = 21;
    /// The PA fan, high = on.
    pub const FAN_GPIO: u8 = 41;
    /// The PA thermistor's pad (ADC2 channel 3).
    pub const NTC_GPIO: u8 = 14;
    /// The LED, active high: the TX LED.
    pub const LED_GPIO: u8 = 18;
    /// The SD card's chip select on the radio's SPI bus, parked high (deselected).
    pub const SD_CS_GPIO: u8 = 10;
    /// The SX1262's NRESET.
    pub const LORA_NRESET_GPIO: u8 = 3;
    /// The battery divider's pad (ADC1 channel 3).
    pub const BATTERY_GPIO: u8 = 4;
    /// How long the radio's supply gets before the radio is touched, ms (MeshCore's 10 ms).
    pub const RADIO_POWER_SETTLE_MS: u32 = 10;
    /// Every GPIO the firmware may drive: the SX1262 (NRESET 3, MOSI 11, SCK 13, NSS 15), the
    /// SD card's chip select, the LED, RXEN, the radio's supply, the fan, and the RS-232 bridge's
    /// TX (43, feature `rs232-bridge`).
    pub const DRIVEN: &[u8] = &[
        LORA_NRESET_GPIO,
        SD_CS_GPIO,
        11,
        13,
        15,
        LED_GPIO,
        RXEN_GPIO,
        RADIO_POWER_GPIO,
        FAN_GPIO,
        43,
    ];
    /// GPIOs taken as inputs or analog pads: the BOOT button 0 (the deep-sleep wake), DIO1 1,
    /// the battery pad, MISO 12, the thermistor, BUSY 38 and the RS-232 bridge's RX 44.
    pub const INPUTS: &[u8] = &[0, 1, BATTERY_GPIO, 12, NTC_GPIO, 38, 44];
    /// GPIOs never touched: the GPS (MCU RX 5, MCU TX 6, PPS 7, WAKE 16), the OLED's I2C (8, 9),
    /// the user button 17 and the octal PSRAM 33 to 37.
    pub const NEVER_DRIVEN: &[u8] = &[5, 6, 7, 8, 9, 16, 17, 33, 34, 35, 36, 37];
    /// The SX126x setting cap, dBm: MeshCore's `MAX_LORA_TX_POWER` (about 32 dBm out of the PA).
    pub const MAX_TX_DBM: i8 = 22;
    /// The SX126x setting a fresh node starts with, dBm (about 20 dBm out of the PA).
    pub const DEFAULT_TX_DBM: i8 = 10;
    /// A full 2S pack, mV (two cells at 4.2 V): the `adc.multiplier` reply's reference. The
    /// firmware reports millivolts; the phone app turns them into a percentage, as it does for
    /// MeshCore's T-Beam 1W (6.0 V empty, 8.4 V full).
    pub const BATTERY_FULL_MV: u16 = 8400;
    /// The battery reading: GPIO4 (ADC1 channel 3), a ×3 divider that is always connected, read
    /// with MeshCore's 12-bit conversion.
    pub const BATTERY: BatterySpec = BatterySpec {
        multiplier_e4: MULTIPLIER_E4_TBEAM_1W,
        ctrl: AdcCtrl::None,
        channel: CHANNEL_GPIO4,
        scale: AdcScale::Meshcore12Bit,
    };
}

/// The B&Q Station G2's pins and power limits, shared with the host tests (`g2_pins`), which
/// check the board module against them.
pub mod station_g2 {
    /// The SX1262's NRESET.
    pub const LORA_NRESET_GPIO: u8 = 21;
    /// The user button, active low. Not an RTC GPIO, so it cannot wake the chip from deep sleep.
    pub const BUTTON_GPIO: u8 = 38;
    /// Every GPIO the firmware drives: the SX1262 (NSS 11, SCK 12, MOSI 13, NRESET 21).
    pub const DRIVEN: &[u8] = &[11, 12, 13, LORA_NRESET_GPIO];
    /// GPIOs taken as inputs: MISO 14, the user button, BUSY 47 and DIO1 48.
    pub const INPUTS: &[u8] = &[14, BUTTON_GPIO, 47, 48];
    /// GPIOs never touched: the OLED's I2C (5, 6), the GPS connector (MCU TX 7, MCU RX 15) and
    /// the octal PSRAM 33 to 37 (MeshCore's variant has a commented-out TX LED on 35).
    pub const NEVER_DRIVEN: &[u8] = &[5, 6, 7, 15, 33, 34, 35, 36, 37];
    /// The SX126x setting cap, dBm. Above it the PA behind the radio is damaged (MeshCore's
    /// `MAX_LORA_TX_POWER=19`, "max output without burning out the PA"; Meshtastic's
    /// `SX126X_MAX_POWER 19`).
    pub const MAX_TX_DBM: i8 = 19;
    /// The SX126x setting a fresh node starts with, dBm (about 27 dBm out of the PA, MeshCore's
    /// `LORA_TX_POWER=7`).
    pub const DEFAULT_TX_DBM: i8 = 7;
}

/// The LilyGo T-Beam Supreme's pins, shared with the host tests (`tbeam_supreme_pins`), which
/// check the board module against them.
pub mod tbeam_supreme {
    /// The SX1262's chip select.
    pub const LORA_NSS_GPIO: u8 = 10;
    /// The SX1262's MOSI.
    pub const LORA_MOSI_GPIO: u8 = 11;
    /// The SX1262's SPI clock.
    pub const LORA_SCK_GPIO: u8 = 12;
    /// The SX1262's NRESET.
    pub const LORA_NRESET_GPIO: u8 = 5;
    /// The PMU's I2C lines (open drain; the clock chip is on them too).
    pub const PMU_SDA_GPIO: u8 = 42;
    /// See [`PMU_SDA_GPIO`].
    pub const PMU_SCL_GPIO: u8 = 41;
    /// Every GPIO the firmware drives: the SX1262 (NRESET 5, NSS 10, MOSI 11, SCK 12) and the
    /// PMU's bus.
    pub const DRIVEN: &[u8] = &[
        LORA_NRESET_GPIO,
        LORA_NSS_GPIO,
        LORA_MOSI_GPIO,
        LORA_SCK_GPIO,
        PMU_SCL_GPIO,
        PMU_SDA_GPIO,
    ];
    /// GPIOs taken as inputs: the BOOT button 0 (the deep-sleep wake), DIO1 1, BUSY 4, MISO 13.
    pub const INPUTS: &[u8] = &[0, 1, 4, 13];
    /// GPIOs never touched: the GPS (PPS 6, WAKE 7, MCU TX 8, MCU RX 9), the clock chip's
    /// interrupt 14, the OLED's I2C (17, 18), the IMU (interrupt 33, chip select 34), the SD
    /// card's and IMU's SPI (35, 36, 37), the PMU's interrupt 40 and the SD card's chip select 47.
    pub const NEVER_DRIVEN: &[u8] = &[6, 7, 8, 9, 14, 17, 18, 33, 34, 35, 36, 37, 40, 47];
    /// How long the radio's rail (ALDO3) gets before the radio is touched, ms. Neither MeshCore
    /// nor Meshtastic states a time for it; twice the 10 ms of the T-Beam 1W's radio supply.
    pub const RADIO_POWER_SETTLE_MS: u32 = 20;
    /// The SX1262's own maximum, dBm: no PA behind it.
    pub const MAX_TX_DBM: i8 = 22;
}

/// The front-end module on a Heltec V4 board.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FemKind {
    /// KCT8103L (V4.3 and later, V4-R8): CTX on GPIO5 selects the receive path (low = through
    /// the LNA); DIO2 selects TX.
    Kct8103l,
    /// GC1109 (V4.2): CPS on GPIO46 selects the PA (high while transmitting).
    Gc1109,
}

impl FemKind {
    /// The part name for the log.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Kct8103l => "KCT8103L",
            Self::Gc1109 => "GC1109",
        }
    }
}

/// The FEM a Heltec V4 carries, from a read of GPIO2 (the FEM's CSD, an undriven input
/// without pull) taken 1 ms after the FEM's supply came up: the KCT8103L board pulls CSD up, the
/// GC1109 board pulls it down (upstream MeshCore `LoRaFEMControl`, Heltec's V4.3 schematic as
/// ZephCore's V4.3 devicetree cites it).
pub const fn fem_from_probe(csd_high: bool) -> FemKind {
    if csd_high {
        FemKind::Kct8103l
    } else {
        FemKind::Gc1109
    }
}

/// How many times the boot reads CSD to decide the FEM.
pub const FEM_PROBE_READS: u8 = 5;

/// The FEM from `high` high readings out of `total` reads of CSD: the majority decides. A tie
/// (even `total` only) reads as the KCT8103L, whose CTX line then gets driven to a defined level.
/// One stray read on its own can no longer leave a V4.3's CTX floating.
pub const fn fem_from_reads(high: u8, total: u8) -> FemKind {
    fem_from_probe(high as u16 * 2 >= total as u16)
}

/// Whether the reads disagreed (some high, some low), which the boot logs as a warning.
pub const fn reads_disagree(high: u8, total: u8) -> bool {
    high != 0 && high != total
}

/// The SX126x setting a fresh node starts with, dBm: the board's default when it has one,
/// otherwise `fallback` (ZephCore's 22), never above the board's cap `max`.
pub const fn default_tx_power_dbm(board_default: Option<i8>, fallback: i8, max: i8) -> i8 {
    let v = match board_default {
        Some(v) => v,
        None => fallback,
    };
    if v < max { v } else { max }
}

/// The three Heltec WiFi LoRa 32 boards: the facts the board modules use and the host tests
/// check against each other.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeltecVariant {
    /// V3 (ESP32-S3FN8, 8 MB flash, no PSRAM, CP2102 on UART0, no FEM).
    V3,
    /// V4.2 and V4.3 (ESP32-S3R2, 16 MB flash, 2 MB quad PSRAM, native USB, GC1109 or KCT8103L).
    V4,
    /// V4-R8 (ESP32-S3R8, 16 MB flash, 8 MB octal PSRAM, native USB, KCT8103L).
    V4R8,
}

/// The VFEM_Ctrl GPIO (the FEM's supply LDO, high = on) on the V4 and V4-R8.
pub const FEM_VFEM_GPIO: u8 = 7;
/// The FEM's CSD (chip enable, high = on; the probe input) on the V4 and V4-R8.
pub const FEM_CSD_GPIO: u8 = 2;
/// The KCT8103L's CTX (receive path: low = LNA, high = bypass) on the V4.3 and V4-R8.
pub const FEM_CTX_GPIO: u8 = 5;
/// The GC1109's CPS (high = PA, while transmitting) on the V4.2.
pub const FEM_CPS_GPIO: u8 = 46;

impl HeltecVariant {
    /// The PSRAM the board carries.
    pub const fn psram(self) -> PsramKind {
        match self {
            Self::V3 => PsramKind::None,
            Self::V4 => PsramKind::Quad2M,
            Self::V4R8 => PsramKind::Octal8M,
        }
    }

    /// The wired link: the V3's USB connector goes through a CP2102 to UART0 (ZephCore's
    /// `zephcore,companion-uart = &uart0`); the V4 and V4-R8 use the chip's USB.
    pub const fn wired(self) -> WiredKind {
        match self {
            Self::V3 => WiredKind::UART0_115200,
            Self::V4 | Self::V4R8 => WiredKind::UsbJtag,
        }
    }

    /// The white LED (active high): GPIO35, on the V4-R8 GPIO46 (GPIO35 is a PSRAM pad there).
    pub const fn led_gpio(self) -> u8 {
        match self {
            Self::V3 | Self::V4 => 35,
            Self::V4R8 => 46,
        }
    }

    /// The board's marker names.
    pub const fn names(self) -> &'static ProjectNames {
        match self {
            Self::V3 => &HELTEC_V3_NAMES,
            Self::V4 => &HELTEC_V4_NAMES,
            Self::V4R8 => &HELTEC_V4R8_NAMES,
        }
    }

    /// The SX126x setting cap, dBm (22 on all three; on the V4 and V4-R8 about 28 dBm out of
    /// the FEM, MeshCore's `MAX_LORA_TX_POWER`).
    pub const fn max_tx_dbm(self) -> i8 {
        22
    }

    /// The SX126x setting a fresh node starts with, dBm: MeshCore's `LORA_TX_POWER=10` on the
    /// V4 and V4-R8 (about 22 dBm out of the FEM); none on the V3 (no FEM: ZephCore's 22).
    pub const fn default_tx_dbm(self) -> Option<i8> {
        match self {
            Self::V3 => None,
            Self::V4 | Self::V4R8 => Some(10),
        }
    }

    /// Every GPIO the firmware may drive on this board, with any FEM: the SX1262 (NSS 8, SCK 9,
    /// MOSI 10, NRESET 12), the LED, the FEM lines (V4: both FEMs' control lines, only one of
    /// which a board drives) and the wired link's TX (V3: GPIO43).
    pub const fn driven(self) -> &'static [u8] {
        match self {
            Self::V3 => &[8, 9, 10, 12, 35, 43],
            Self::V4 => &[
                8,
                9,
                10,
                12,
                35,
                FEM_VFEM_GPIO,
                FEM_CSD_GPIO,
                FEM_CTX_GPIO,
                FEM_CPS_GPIO,
            ],
            Self::V4R8 => &[8, 9, 10, 12, 46, FEM_VFEM_GPIO, FEM_CSD_GPIO, FEM_CTX_GPIO],
        }
    }

    /// The battery divider on GPIO1: MeshCore's multiplier for the board and how GPIO37 switches
    /// the divider (the V4-R8 has no switch: GPIO37 is a PSRAM pad there).
    pub const fn battery(self) -> BatterySpec {
        match self {
            Self::V3 => BatterySpec {
                multiplier_e4: MULTIPLIER_E4_V3_V4,
                ctrl: AdcCtrl::Probe,
                channel: CHANNEL_GPIO1,
                scale: AdcScale::Meshcore10Bit,
            },
            Self::V4 => BatterySpec {
                multiplier_e4: MULTIPLIER_E4_V3_V4,
                ctrl: AdcCtrl::ActiveHigh,
                channel: CHANNEL_GPIO1,
                scale: AdcScale::Meshcore10Bit,
            },
            Self::V4R8 => BatterySpec {
                multiplier_e4: MULTIPLIER_E4_V4R8,
                ctrl: AdcCtrl::None,
                channel: CHANNEL_GPIO1,
                scale: AdcScale::Meshcore10Bit,
            },
        }
    }

    /// GPIOs the firmware never drives on this board: the Vext rail switch, the display (OLED
    /// and TFT variants), the GPS header, and on the V4-R8 the octal PSRAM pads GPIO33 to GPIO37
    /// (which include the V3 and V4's battery divider switch, GPIO37: the battery reading drives
    /// that one on the V3 and V4 only, see `chip::battery`).
    pub const fn never_driven(self) -> &'static [u8] {
        match self {
            // Vext 36, OLED 17/18/21, GPS 26/47/48 (ZephCore's V3 overlay); ADC_Ctrl 37 is the
            // battery reading's.
            Self::V3 => &[17, 18, 21, 26, 36, 47, 48],
            // Vext 36, OLED 17/18/21, TFT 3/4/15/16/33, GPS 34/38/39/40/41/42; ADC_Ctrl 37 is the
            // battery reading's.
            Self::V4 => &[3, 4, 15, 16, 17, 18, 21, 33, 34, 36, 38, 39, 40, 41, 42],
            // PSRAM 33-37, Vext 40, OLED 17/18/21, TFT 4/15/16/44/45/47/48, GPS 38/39/41/42.
            Self::V4R8 => &[
                4, 15, 16, 17, 18, 21, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 44, 45, 47, 48,
            ],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_psram_cap_decodes_as_esptool() {
        assert_eq!(decode_psram_cap(0, false), EmbeddedPsram::None);
        assert_eq!(decode_psram_cap(1, false), EmbeddedPsram::Octal8M);
        assert_eq!(decode_psram_cap(2, false), EmbeddedPsram::Quad2M);
        assert_eq!(decode_psram_cap(3, false), EmbeddedPsram::Octal16M);
        assert_eq!(decode_psram_cap(0, true), EmbeddedPsram::Mb4);
        for (cap, v) in [(1, 5), (2, 6), (3, 7)] {
            assert_eq!(decode_psram_cap(cap, true), EmbeddedPsram::Unknown(v));
        }
        // Only the field's two bits count.
        assert_eq!(decode_psram_cap(0b1111_1101, false), EmbeddedPsram::Octal8M);
    }

    #[test]
    fn only_the_octal_parts_are_octal() {
        let all = [
            EmbeddedPsram::None,
            EmbeddedPsram::Octal8M,
            EmbeddedPsram::Quad2M,
            EmbeddedPsram::Octal16M,
            EmbeddedPsram::Mb4,
            EmbeddedPsram::Unknown(5),
        ];
        let octal: std::vec::Vec<_> = all.iter().filter(|p| p.octal()).collect();
        assert_eq!(octal, [&EmbeddedPsram::Octal8M, &EmbeddedPsram::Octal16M]);
        for p in all {
            assert!(!p.label().is_empty());
        }
    }

    #[test]
    fn a_v3_or_v4_image_on_an_octal_part_halts() {
        for board in [PsramKind::None, PsramKind::Quad2M] {
            for chip in [EmbeddedPsram::Octal8M, EmbeddedPsram::Octal16M] {
                assert_eq!(psram_verdict(board, chip), PsramVerdict::Halt, "{board:?}");
            }
        }
    }

    #[test]
    fn an_octal_image_on_another_part_halts() {
        for chip in [
            EmbeddedPsram::None,
            EmbeddedPsram::Quad2M,
            EmbeddedPsram::Octal16M,
            EmbeddedPsram::Mb4,
            EmbeddedPsram::Unknown(7),
        ] {
            assert_eq!(
                psram_verdict(PsramKind::Octal8M, chip),
                PsramVerdict::Halt,
                "{chip:?}"
            );
        }
        assert_eq!(
            psram_verdict(PsramKind::Octal8M, EmbeddedPsram::Octal8M),
            PsramVerdict::Match
        );
    }

    #[test]
    fn readings_nobody_vouches_for_halt() {
        for board in [PsramKind::None, PsramKind::Quad2M] {
            for chip in [
                EmbeddedPsram::Mb4,
                EmbeddedPsram::Unknown(5),
                EmbeddedPsram::Unknown(6),
            ] {
                assert_eq!(psram_verdict(board, chip), PsramVerdict::Halt);
            }
        }
    }

    #[test]
    fn the_board_chips_match_and_the_v3_v4_swap_only_warns() {
        assert_eq!(
            psram_verdict(PsramKind::None, EmbeddedPsram::None),
            PsramVerdict::Match
        );
        assert_eq!(
            psram_verdict(PsramKind::Quad2M, EmbeddedPsram::Quad2M),
            PsramVerdict::Match
        );
        assert_eq!(
            psram_verdict(PsramKind::None, EmbeddedPsram::Quad2M),
            PsramVerdict::Mismatch
        );
        assert_eq!(
            psram_verdict(PsramKind::Quad2M, EmbeddedPsram::None),
            PsramVerdict::Mismatch
        );
    }

    #[test]
    fn every_heltec_board_passes_the_guard_on_its_own_chip() {
        for (v, chip) in [
            (HeltecVariant::V3, decode_psram_cap(0, false)),
            (HeltecVariant::V4, decode_psram_cap(2, false)),
            (HeltecVariant::V4R8, decode_psram_cap(1, false)),
        ] {
            assert_eq!(psram_verdict(v.psram(), chip), PsramVerdict::Match, "{v:?}");
        }
    }

    #[test]
    fn the_fem_probe_reads_a_pull_up_as_the_kct8103l() {
        assert_eq!(fem_from_probe(true), FemKind::Kct8103l);
        assert_eq!(fem_from_probe(false), FemKind::Gc1109);
        assert_eq!(FemKind::Kct8103l.label(), "KCT8103L");
        assert_eq!(FemKind::Gc1109.label(), "GC1109");
    }

    #[test]
    fn only_the_v3_takes_the_uart() {
        assert_eq!(
            HeltecVariant::V3.wired(),
            WiredKind::Uart0 { baud: 115_200 }
        );
        assert_eq!(HeltecVariant::V4.wired(), WiredKind::UsbJtag);
        assert_eq!(HeltecVariant::V4R8.wired(), WiredKind::UsbJtag);
    }

    #[test]
    fn the_marker_names_follow_the_flasher_rules() {
        let all = [
            ("tdeck", TDECK_NAMES),
            ("hv3", HELTEC_V3_NAMES),
            ("hv4", HELTEC_V4_NAMES),
            ("hv4r8", HELTEC_V4R8_NAMES),
            ("tbeam1w", TBEAM_1W_NAMES),
            ("g2", STATION_G2_NAMES),
            ("tbeams3", TBEAM_SUPREME_NAMES),
        ];
        let mut every = std::vec::Vec::new();
        for (alias, n) in all {
            assert_eq!(n.prefix, std::format!("embermesh-{alias}-"));
            for (role, name) in [
                ("companion", n.companion),
                ("repeater", n.repeater),
                ("room-server", n.room_server),
                ("sensor", n.sensor),
                ("kiss", n.kiss),
                ("observer", n.observer),
            ] {
                assert_eq!(name, std::format!("{}{role}", n.prefix));
                // The app descriptor's field holds 31 bytes and a NUL.
                assert!(name.len() < 32, "{name}");
                // No other board's prefix matches it (hv4 against hv4r8).
                for (_, other) in all.iter().filter(|(a, _)| *a != alias) {
                    assert!(!name.starts_with(other.prefix), "{name}");
                }
                every.push(name);
            }
        }
        // The T-Deck companion keeps the name its nodes already carry.
        assert_eq!(TDECK_NAMES.companion, "embermesh-tdeck-companion");
        let n = every.len();
        every.sort_unstable();
        every.dedup();
        assert_eq!(every.len(), n);
        assert_eq!(HeltecVariant::V3.names(), &HELTEC_V3_NAMES);
        assert_eq!(HeltecVariant::V4.names(), &HELTEC_V4_NAMES);
        assert_eq!(HeltecVariant::V4R8.names(), &HELTEC_V4R8_NAMES);
    }

    #[test]
    fn the_default_tx_power_is_capped() {
        assert_eq!(default_tx_power_dbm(None, 22, 22), 22);
        assert_eq!(default_tx_power_dbm(Some(10), 22, 22), 10);
        assert_eq!(default_tx_power_dbm(Some(30), 22, 22), 22);
        assert_eq!(default_tx_power_dbm(None, 22, 17), 17);
        assert_eq!(default_tx_power_dbm(Some(-9), 22, 22), -9);
    }

    #[test]
    fn the_fem_boards_start_quiet() {
        for v in [HeltecVariant::V4, HeltecVariant::V4R8] {
            assert_eq!(v.max_tx_dbm(), 22);
            assert_eq!(v.default_tx_dbm(), Some(10));
        }
        assert_eq!(HeltecVariant::V3.max_tx_dbm(), 22);
        assert_eq!(HeltecVariant::V3.default_tx_dbm(), None);
    }

    #[test]
    fn the_majority_of_reads_decides_the_fem() {
        let n = FEM_PROBE_READS;
        assert_eq!(fem_from_reads(n, n), FemKind::Kct8103l);
        assert_eq!(fem_from_reads(0, n), FemKind::Gc1109);
        // One wrong read either way does not change the answer.
        assert_eq!(fem_from_reads(n - 1, n), FemKind::Kct8103l);
        assert_eq!(fem_from_reads(1, n), FemKind::Gc1109);
        assert_eq!(fem_from_reads(3, 5), FemKind::Kct8103l);
        assert_eq!(fem_from_reads(2, 5), FemKind::Gc1109);
        // A tie reads as the KCT8103L.
        assert_eq!(fem_from_reads(2, 4), FemKind::Kct8103l);
        assert_eq!(fem_from_reads(1, 4), FemKind::Gc1109);
        assert!(!reads_disagree(0, n));
        assert!(!reads_disagree(n, n));
        assert!(reads_disagree(1, n));
        assert!(reads_disagree(n - 1, n));
    }

    #[test]
    fn no_board_drives_a_pin_it_must_not() {
        for v in [HeltecVariant::V3, HeltecVariant::V4, HeltecVariant::V4R8] {
            for p in v.driven() {
                assert!(!v.never_driven().contains(p), "{v:?} drives GPIO{p}");
            }
            assert!(v.driven().contains(&v.led_gpio()), "{v:?}");
        }
        // The octal PSRAM pads, the V4-R8's Vext, and the V3's and V4's Vext. Their ADC switch,
        // GPIO37, is the battery reading's alone (never on the V4-R8: a PSRAM pad there).
        for p in 33..=37 {
            assert!(HeltecVariant::V4R8.never_driven().contains(&p));
        }
        assert!(HeltecVariant::V4R8.never_driven().contains(&40));
        for v in [HeltecVariant::V3, HeltecVariant::V4] {
            assert!(v.never_driven().contains(&36));
            assert!(!v.never_driven().contains(&37));
            assert!(!v.driven().contains(&37));
            assert_eq!(v.led_gpio(), 35);
        }
        // The V4-R8 always has the KCT8103L: its GPIO46 is the LED, never a CPS.
        assert_eq!(HeltecVariant::V4R8.led_gpio(), FEM_CPS_GPIO);
        // The V3 has no FEM lines at all.
        for p in [FEM_VFEM_GPIO, FEM_CSD_GPIO, FEM_CTX_GPIO, FEM_CPS_GPIO] {
            assert!(!HeltecVariant::V3.driven().contains(&p));
        }
    }

    #[test]
    fn only_a_board_with_the_adc_switch_may_drive_gpio37() {
        for v in [HeltecVariant::V3, HeltecVariant::V4, HeltecVariant::V4R8] {
            let switched = v.battery().ctrl != AdcCtrl::None;
            assert_eq!(switched, !v.never_driven().contains(&37), "{v:?}");
        }
        assert_eq!(HeltecVariant::V3.battery().ctrl, AdcCtrl::Probe);
        assert_eq!(HeltecVariant::V4.battery().ctrl, AdcCtrl::ActiveHigh);
        assert_eq!(HeltecVariant::V4R8.battery().ctrl, AdcCtrl::None);
        assert_eq!(
            HeltecVariant::V3.battery().multiplier_e4,
            MULTIPLIER_E4_V3_V4
        );
        assert_eq!(
            HeltecVariant::V4.battery().multiplier_e4,
            MULTIPLIER_E4_V3_V4
        );
        assert_eq!(
            HeltecVariant::V4R8.battery().multiplier_e4,
            MULTIPLIER_E4_V4R8
        );
    }

    #[test]
    fn the_psram_follows_the_part() {
        assert_eq!(HeltecVariant::V3.psram(), PsramKind::None);
        assert_eq!(HeltecVariant::V4.psram(), PsramKind::Quad2M);
        assert_eq!(HeltecVariant::V4R8.psram(), PsramKind::Octal8M);
    }
}
