//! LR2021 opcodes, command arguments and IRQ/error bits (LR20xx datasheet
//! rev 2.1; encodings as Semtech's lr20xx_driver v2.0.2 sends them).

// System (§6).
/// Sent as a command it clears the cause of the last reset, which a bare status read does not
/// (`lr20xx_system_clear_reset_status_info`).
pub const GET_STATUS: u16 = 0x0100;
pub const GET_VERSION: u16 = 0x0101;
pub const WRITE_REGMEM32: u16 = 0x0104;
pub const READ_REGMEM32: u16 = 0x0106;
pub const GET_ERRORS: u16 = 0x0110;
pub const CLEAR_ERRORS: u16 = 0x0111;
pub const SET_DIO_FUNCTION: u16 = 0x0112;
pub const SET_DIO_RF_SWITCH_CFG: u16 = 0x0113;
pub const SET_DIO_IRQ_CFG: u16 = 0x0115;
pub const CLEAR_IRQ: u16 = 0x0116;
pub const GET_AND_CLEAR_IRQ: u16 = 0x0117;
pub const CLEAR_RX_FIFO: u16 = 0x011E;
pub const CLEAR_TX_FIFO: u16 = 0x011F;
pub const SET_TCXO_MODE: u16 = 0x0120;
pub const CALIBRATE: u16 = 0x0122;
pub const CALIBRATE_FRONT_END: u16 = 0x0123;
pub const SET_SLEEP: u16 = 0x0127;
pub const SET_STANDBY: u16 = 0x0128;
pub const ENABLE_PRAM: u16 = 0x012D;

// FIFO.
pub const READ_RX_FIFO: u16 = 0x0001;
pub const WRITE_TX_FIFO: u16 = 0x0002;

// Radio common (§7).
pub const SET_RF_FREQ: u16 = 0x0200;
pub const SET_RX_PATH: u16 = 0x0201;
pub const SET_PA_CFG: u16 = 0x0202;
pub const SET_TX_PARAMS: u16 = 0x0203;
pub const SET_RX_TX_FALLBACK_MODE: u16 = 0x0206;
pub const SET_PACKET_TYPE: u16 = 0x0207;
pub const GET_RSSI_INST: u16 = 0x020B;
pub const SET_RX: u16 = 0x020C;
pub const SET_TX: u16 = 0x020D;
pub const GET_RX_PACKET_LENGTH: u16 = 0x0212;

// LoRa (§9).
pub const SET_LORA_MODULATION_PARAMS: u16 = 0x0220;
pub const SET_LORA_PACKET_PARAMS: u16 = 0x0221;
pub const SET_LORA_SYNCWORD: u16 = 0x0223;
pub const SET_LORA_CAD_PARAMS: u16 = 0x0227;
pub const SET_LORA_CAD: u16 = 0x0228;
pub const GET_LORA_PACKET_STATUS: u16 = 0x022A;

// Arguments.
pub const STANDBY_RC: u8 = 0x00;
pub const PACKET_TYPE_LORA: u8 = 0x00;
pub const FALLBACK_STDBY_RC: u8 = 0x01;
/// Calibrate: every block of Table 6-28 (LF/HF RC, PLL, AAF, MU, PA offset).
pub const CALIBRATE_ALL: u8 = 0x6F;
/// SetSleep config: RAM retention on, 32 kHz clock off.
pub const SLEEP_RETENTION: u8 = 0x02;
/// SetSleep config: no retention, no 32 kHz clock (power-off).
pub const SLEEP_NONE: u8 = 0x00;
pub const DIO_FUNC_IRQ: u8 = 0x01;
pub const DIO_FUNC_RF_SWITCH: u8 = 0x02;
pub const DIO_DRIVE_NONE: u8 = 0x00;
pub const DIO_DRIVE_PULL_DOWN: u8 = 0x01;
pub const DIO_DRIVE_PULL_UP: u8 = 0x02;
pub const RX_PATH_LF: u8 = 0x00;
pub const RX_PATH_HF: u8 = 0x01;
pub const RX_BOOST_OFF: u8 = 0x00;
pub const RX_BOOST_MAX: u8 = 0x07;
/// SetTxParams ramp time: 48 µs, as ZephCore programs it.
pub const RAMP_48_US: u8 = 0x05;
/// Packet params byte 3: explicit header, CRC on, standard IQ.
pub const PKT_EXPLICIT_CRC_STD_IQ: u8 = 0x02;
/// CAD exit mode: fallback (STDBY_RC) whatever the result (Table 6-18).
pub const CAD_EXIT_STANDBY: u8 = 0x00;
/// CAD exit mode: transmit when the channel is clear, else STDBY_RC.
pub const CAD_EXIT_TX: u8 = 0x10;
/// Largest CAD timeout, in 32 MHz periods (24 bits); also the TX timeout of a CAD-to-TX run.
pub const CAD_LBT_MAX_STEPS: u64 = 0x00FF_FFFF;
/// 32 MHz periods per millisecond.
pub const CAD_LBT_STEPS_PER_MS: u64 = 32_000;
/// Margin added to airtime +25% for the CAD-to-TX timeout, ms.
pub const CAD_LBT_TX_MARGIN_MS: u64 = 50;
/// Best-effort CAD, the vendor-recommended PNR delta (§6.3.11).
pub const CAD_PNR_DELTA: u8 = 8;
/// SetRx timeout for continuous RX.
pub const RX_CONTINUOUS: u32 = 0x00FF_FFFF;
/// SetRx/SetTx timeouts count 32.768 kHz RTC periods (§6.3.17).
pub const RTC_HZ: u32 = 32_768;

// Stat1 command status (Table 6-38, bits 2:1).
pub const CMD_STATUS_OK: u8 = 2;
pub const CMD_STATUS_DATA: u8 = 3;

// Chip modes (stat2 bits 2:0).
pub const CHIP_MODE_STBY_RC: u8 = 1;
pub const CHIP_MODE_RX: u8 = 4;
pub const CHIP_MODE_TX: u8 = 5;

// Causes of the last reset (stat2 bits 7:4, `lr20xx_system_reset_status_t`). The others are 0,
// cleared, and the wake-ups from sleep: 5 by NSS, 6 by the RTC.
pub const RESET_POWER: u8 = 1;
pub const RESET_PIN: u8 = 2;

// IRQ bits (§6.6).
pub const IRQ_PREAMBLE_DETECTED: u32 = 1 << 5;
pub const IRQ_SYNC_WORD_HEADER_VALID: u32 = 1 << 6;
pub const IRQ_CAD_DETECTED: u32 = 1 << 7;
pub const IRQ_LORA_HEADER_ERROR: u32 = 1 << 9;
pub const IRQ_ERROR: u32 = 1 << 16;
pub const IRQ_CMD_ERROR: u32 = 1 << 17;
pub const IRQ_RX_DONE: u32 = 1 << 18;
pub const IRQ_TX_DONE: u32 = 1 << 19;
pub const IRQ_CAD_DONE: u32 = 1 << 20;
pub const IRQ_TIMEOUT: u32 = 1 << 21;
pub const IRQ_CRC_ERROR: u32 = 1 << 22;
/// The SDK's `LR20XX_SYSTEM_IRQ_ALL_MASK`: every bit but 11-15 (PA_OVP_OCP
/// and the reserved bits).
pub const IRQ_ALL: u32 = 0xFFFF_07FF;
/// IRQs routed to the IRQ DIO: the handled events plus HEADER_VALID.
/// PREAMBLE_DETECTED stays poll-only (it fires on noise).
pub const DIO_IRQ_MASK: u32 = IRQ_RX_DONE
    | IRQ_SYNC_WORD_HEADER_VALID
    | IRQ_TX_DONE
    | IRQ_CAD_DONE
    | IRQ_CAD_DETECTED
    | IRQ_TIMEOUT
    | IRQ_CRC_ERROR
    | IRQ_LORA_HEADER_ERROR
    | IRQ_ERROR
    | IRQ_CMD_ERROR;

// GetErrors bits.
pub const ERR_HF_XOSC_START: u16 = 1 << 0;
pub const ERR_SRC_SATURATION_CALIB: u16 = 1 << 14;

// Patch RAM (§22.3).
pub const PRAM_BASE: u32 = 0x0080_1000;
pub const PRAM_MAGIC_ADDR: u32 = 0x0080_0FF8;
pub const PRAM_TYPE_VERSION_ADDR: u32 = 0x0080_0FFC;
pub const PRAM_MAGIC: u32 = 0x600D_B002;
/// WriteRegMem32 / ReadRegMem32 word limit per command.
pub const REGMEM_MAX_WORDS: usize = 32;
/// The only firmware the vendored PRAM image is for: 1.24.
pub const PRAM_FW_VERSION: u16 = 0x0118;
