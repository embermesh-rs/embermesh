//! LR1110 opcodes, command arguments and IRQ/error bits, as Semtech's
//! lr11xx_driver (SWDR001) encodes them (`lr11xx_system.c`,
//! `lr11xx_radio.c`, `lr11xx_regmem.c` and their `_types.h`).

// System.
/// Sent as a command it clears the cause of the last reset, which a bare status read does not
/// (`lr11xx_system_clear_reset_status_info`).
pub const GET_STATUS: u16 = 0x0100;
pub const GET_VERSION: u16 = 0x0101;
pub const WRITE_BUFFER8: u16 = 0x0109;
pub const READ_BUFFER8: u16 = 0x010A;
pub const CLEAR_RX_BUFFER: u16 = 0x010B;
pub const WRITE_REGMEM32_MASK: u16 = 0x010C;
pub const GET_ERRORS: u16 = 0x010D;
pub const CLEAR_ERRORS: u16 = 0x010E;
pub const CALIBRATE: u16 = 0x010F;
pub const SET_REG_MODE: u16 = 0x0110;
pub const CALIBRATE_IMAGE: u16 = 0x0111;
pub const SET_DIO_AS_RF_SWITCH: u16 = 0x0112;
pub const SET_DIO_IRQ_PARAMS: u16 = 0x0113;
pub const CLEAR_IRQ: u16 = 0x0114;
pub const SET_TCXO_MODE: u16 = 0x0117;
pub const SET_SLEEP: u16 = 0x011B;
pub const SET_STANDBY: u16 = 0x011C;
pub const DRIVE_DIO_IN_SLEEP_MODE: u16 = 0x012A;

// Radio.
pub const GET_RX_BUFFER_STATUS: u16 = 0x0203;
pub const GET_PACKET_STATUS: u16 = 0x0204;
pub const GET_RSSI_INST: u16 = 0x0205;
pub const SET_RX: u16 = 0x0209;
pub const SET_TX: u16 = 0x020A;
pub const SET_RF_FREQUENCY: u16 = 0x020B;
pub const SET_CAD_PARAMS: u16 = 0x020D;
pub const SET_PACKET_TYPE: u16 = 0x020E;
pub const SET_MODULATION_PARAMS: u16 = 0x020F;
pub const SET_PACKET_PARAMS: u16 = 0x0210;
pub const SET_TX_PARAMS: u16 = 0x0211;
pub const SET_RX_TX_FALLBACK_MODE: u16 = 0x0213;
pub const SET_PA_CONFIG: u16 = 0x0215;
pub const SET_CAD: u16 = 0x0218;
pub const SET_RX_BOOSTED: u16 = 0x0227;
pub const SET_LORA_SYNC_WORD: u16 = 0x022B;
pub const GET_LORA_RX_HEADER_INFOS: u16 = 0x0230;

// Arguments.
pub const STANDBY_RC: u8 = 0x00;
pub const PACKET_TYPE_LORA: u8 = 0x02;
pub const FALLBACK_STDBY_RC: u8 = 0x01;
/// Calibrate: all six blocks (LF RC, HF RC, PLL, ADC, image, PLL TX).
pub const CALIBRATE_ALL: u8 = 0x3F;
pub const REG_MODE_LDO: u8 = 0x00;
pub const REG_MODE_DCDC: u8 = 0x01;
pub const PA_SEL_HP: u8 = 0x01;
pub const PA_SUPPLY_VBAT: u8 = 0x01;
/// SetTxParams ramp time: 48 µs (`LR11XX_RADIO_RAMP_48_US`).
pub const RAMP_48_US: u8 = 0x02;
pub const HEADER_EXPLICIT: u8 = 0x00;
pub const CRC_ON: u8 = 0x01;
pub const IQ_STANDARD: u8 = 0x00;
/// CAD exit mode: STDBY_RC whatever the result.
pub const CAD_EXIT_STANDBY_RC: u8 = 0x00;
/// SetSleep config bit 0: warm start (configuration retained).
pub const SLEEP_WARM: u8 = 0x01;
/// SetSleep config: cold start, no RTC wake-up.
pub const SLEEP_COLD: u8 = 0x00;
/// SetRx timeout for continuous RX.
pub const RX_CONTINUOUS: u32 = 0x00FF_FFFF;
/// SetRx/SetTx/SetTcxoMode timeouts count 32.768 kHz RTC periods.
pub const RTC_HZ: u32 = 32_768;
/// Image calibration grid, MHz (`LR11XX_SYSTEM_IMAGE_CALIBRATION_STEP_IN_MHZ`).
pub const IMAGE_CAL_STEP_MHZ: u32 = 4;
/// GetVersion `type` byte of a chip running its bootloader.
pub const TYPE_BOOTLOADER: u8 = 0xDF;

/// The "high ACP" errata register and bit (`lr11xx_radio_apply_high_acp_workaround`):
/// cleared before every SetRx, SetTx and SetCad.
pub const HIGH_ACP_REG: u32 = 0x00F3_0054;
pub const HIGH_ACP_MASK: u32 = 1 << 30;

// Stat1 command status (`lr11xx_system_command_status_t`).
pub const CMD_STATUS_DATA: u8 = 3;

// Chip modes (stat2 bits 3:1).
pub const CHIP_MODE_STBY_RC: u8 = 1;
pub const CHIP_MODE_RX: u8 = 4;
pub const CHIP_MODE_TX: u8 = 5;

// Causes of the last reset (stat2 bits 7:4, `lr11xx_system_reset_status_t`): power-on or brown-out,
// NRESET, system, watchdog. The others are 0, cleared, and the wake-ups from sleep: 5 by NSS, 6 by
// the RTC.
pub const RESET_ANALOG: u8 = 1;
pub const RESET_WATCHDOG: u8 = 4;

// IRQ bits (`lr11xx_system_irq_mask_t`).
pub const IRQ_TX_DONE: u32 = 1 << 2;
pub const IRQ_RX_DONE: u32 = 1 << 3;
pub const IRQ_PREAMBLE_DETECTED: u32 = 1 << 4;
pub const IRQ_SYNC_WORD_HEADER_VALID: u32 = 1 << 5;
pub const IRQ_HEADER_ERROR: u32 = 1 << 6;
pub const IRQ_CRC_ERROR: u32 = 1 << 7;
pub const IRQ_CAD_DONE: u32 = 1 << 8;
pub const IRQ_CAD_DETECTED: u32 = 1 << 9;
pub const IRQ_TIMEOUT: u32 = 1 << 10;
pub const IRQ_CMD_ERROR: u32 = 1 << 22;
pub const IRQ_ERROR: u32 = 1 << 23;
/// `LR11XX_SYSTEM_IRQ_ALL_MASK`: bits 2-11, 14-25 and 27. The LR1110 raises
/// CMD_ERROR on any ClearIrq whose mask leaves that bit out, so the driver
/// clears with this mask (or ORs CMD_ERROR in).
pub const IRQ_ALL: u32 = 0x0BFF_CFFC;
/// IRQs routed to DIO9, as ZephCore's `lr11xx_apply_modem_config`: the
/// handled events plus SYNC_WORD_HEADER_VALID. PREAMBLE_DETECTED stays
/// poll-only (it fires on noise).
pub const DIO_IRQ_MASK: u32 = IRQ_RX_DONE
    | IRQ_TX_DONE
    | IRQ_TIMEOUT
    | IRQ_CRC_ERROR
    | IRQ_HEADER_ERROR
    | IRQ_SYNC_WORD_HEADER_VALID
    | IRQ_CAD_DONE
    | IRQ_CAD_DETECTED;

/// GetLoraRxHeaderInfos: the received header announced a payload CRC.
pub const RX_HEADER_CRC_ON: u8 = 1 << 4;
