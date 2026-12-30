//! SX126x opcodes, registers and IRQ bits (SX1261/2 datasheet rev 2.2, §11-13).

// Opcodes (§11).
pub const SET_SLEEP: u8 = 0x84;
pub const SET_STANDBY: u8 = 0x80;
pub const SET_TX: u8 = 0x83;
pub const SET_RX: u8 = 0x82;
pub const SET_CAD: u8 = 0xC5;
pub const SET_RX_DUTY_CYCLE: u8 = 0x94;
pub const SET_STOP_RX_TIMER_ON_PREAMBLE: u8 = 0x9F;
pub const SET_REGULATOR_MODE: u8 = 0x96;
pub const CALIBRATE: u8 = 0x89;
pub const CALIBRATE_IMAGE: u8 = 0x98;
pub const SET_PA_CONFIG: u8 = 0x95;
pub const SET_RX_TX_FALLBACK_MODE: u8 = 0x93;
pub const WRITE_REGISTER: u8 = 0x0D;
pub const READ_REGISTER: u8 = 0x1D;
pub const WRITE_BUFFER: u8 = 0x0E;
pub const READ_BUFFER: u8 = 0x1E;
pub const SET_DIO_IRQ_PARAMS: u8 = 0x08;
pub const GET_IRQ_STATUS: u8 = 0x12;
pub const CLEAR_IRQ_STATUS: u8 = 0x02;
pub const SET_DIO2_AS_RF_SWITCH_CTRL: u8 = 0x9D;
pub const SET_DIO3_AS_TCXO_CTRL: u8 = 0x97;
pub const SET_RF_FREQUENCY: u8 = 0x86;
pub const SET_PACKET_TYPE: u8 = 0x8A;
pub const GET_PACKET_TYPE: u8 = 0x11;
pub const SET_TX_PARAMS: u8 = 0x8E;
pub const SET_MODULATION_PARAMS: u8 = 0x8B;
pub const SET_PACKET_PARAMS: u8 = 0x8C;
pub const SET_CAD_PARAMS: u8 = 0x88;
pub const SET_BUFFER_BASE_ADDRESS: u8 = 0x8F;
pub const GET_STATUS: u8 = 0xC0;
pub const GET_RSSI_INST: u8 = 0x15;
pub const GET_RX_BUFFER_STATUS: u8 = 0x13;
pub const GET_PACKET_STATUS: u8 = 0x14;
pub const GET_DEVICE_ERRORS: u8 = 0x17;
pub const CLEAR_DEVICE_ERRORS: u8 = 0x07;

// Command arguments.
pub const STANDBY_RC: u8 = 0x00;
/// Standby with the 32 MHz oscillator running, and with it a TCXO supplied by DIO3.
pub const STANDBY_XOSC: u8 = 0x01;
pub const PACKET_TYPE_LORA: u8 = 0x01;
/// The packet type after a reset.
pub const PACKET_TYPE_GFSK: u8 = 0x00;
pub const REGULATOR_LDO: u8 = 0x00;
pub const REGULATOR_DCDC: u8 = 0x01;
pub const CALIBRATE_ALL: u8 = 0x7F;
/// Only the 64 kHz RC oscillator, which times the sleep of the RX duty cycle.
pub const CALIBRATE_RC64K: u8 = 0x01;
pub const FALLBACK_FS: u8 = 0x40;
pub const SLEEP_WARM_START: u8 = 0x04;
pub const SLEEP_COLD_START: u8 = 0x00;
pub const CAD_ONLY: u8 = 0x00;
/// CAD exit into TX when nothing was detected, into STDBY_RC otherwise (`SX126X_CAD_LBT` in
/// Semtech's sx126x_driver, `LORA_CAD_LBT` in LoRaMac-node).
pub const CAD_LBT: u8 = 0x10;
/// SetRx timeout for continuous RX (Table 13-9).
pub const RX_CONTINUOUS: u32 = 0x00FF_FFFF;
/// SetTxParams ramp time: 800 µs, as ZephCore programs at every site.
pub const RAMP_800_US: u8 = 0x05;
/// SetTxParams ramp time: 40 µs.
pub const RAMP_40_US: u8 = 0x02;
pub const DEVICE_SEL_SX1262: u8 = 0x00;
pub const DEVICE_SEL_SX1261: u8 = 0x01;
pub const PA_LUT: u8 = 0x01;

/// GetStatus chip-mode field (bits 6:4) values.
pub const MODE_STBY_RC: u8 = 2;
/// STDBY_XOSC.
pub const MODE_STBY_XOSC: u8 = 3;
/// FS: the mode `SetRxTxFallbackMode(FALLBACK_FS)` leaves a duty-cycled chip in after a packet.
pub const MODE_FS: u8 = 4;
pub const MODE_RX: u8 = 5;

// Registers (§12).
pub const REG_RETENTION_LIST: u16 = 0x029F;
pub const REG_VERSION_STRING: u16 = 0x0320;
pub const REG_IQ_POLARITY: u16 = 0x0736;
pub const REG_LORA_SYNC_WORD_MSB: u16 = 0x0740;
pub const REG_LORA_RX_HEADER_CRC: u16 = 0x076B;
pub const LORA_RX_HEADER_CRC_ON: u8 = 1 << 4;
pub const REG_TX_MODULATION: u16 = 0x0889;
pub const REG_AGC_RSSI_MEAS_CAL_H: u16 = 0x089C;
pub const REG_AGC_RSSI_MEAS_CAL_L: u16 = 0x089D;
pub const REG_RX_GAIN: u16 = 0x08AC;
/// Undocumented receive register: how far the level must move before the AGC gain follows
/// (0x20 after a reset). The strong-signal fix clears it.
#[cfg(not(feature = "rx-fix-8b5"))]
pub const REG_RX_STRONG_SIGNAL: u16 = 0x08A3;
/// Bench only: the register of the earlier strong-signal fix, which sets its bit 0.
#[cfg(feature = "rx-fix-8b5")]
pub const REG_RX_STRONG_SIGNAL: u16 = 0x08B5;
pub const REG_AGC_GFORST_POWTHR: u16 = 0x08B9;
pub const REG_TX_CLAMP_CFG: u16 = 0x08D8;
pub const REG_OCP: u16 = 0x08E7;
pub const REG_AGC_GAIN_TUNE_1_2: u16 = 0x08F5;

pub const MAX_RETENTION_REGS: usize = 4;
pub const RX_GAIN_BOOST_BITS: u8 = 0x02;
pub const OCP_SX1261: u8 = 0x18; // 60 mA
pub const OCP_SX1262: u8 = 0x38; // 140 mA

// IRQ bits (Table 13-29).
pub const IRQ_TX_DONE: u16 = 1 << 0;
pub const IRQ_RX_DONE: u16 = 1 << 1;
pub const IRQ_PREAMBLE_DETECTED: u16 = 1 << 2;
pub const IRQ_SYNC_WORD_VALID: u16 = 1 << 3;
pub const IRQ_HEADER_VALID: u16 = 1 << 4;
pub const IRQ_HEADER_ERR: u16 = 1 << 5;
pub const IRQ_CRC_ERR: u16 = 1 << 6;
pub const IRQ_CAD_DONE: u16 = 1 << 7;
pub const IRQ_CAD_DETECTED: u16 = 1 << 8;
pub const IRQ_TIMEOUT: u16 = 1 << 9;
pub const IRQ_ALL: u16 = 0x03FF;

/// IRQs enabled globally: everything the driver or the busy gate reads.
pub const IRQ_MASK: u16 = IRQ_TX_DONE
    | IRQ_RX_DONE
    | IRQ_TIMEOUT
    | IRQ_CRC_ERR
    | IRQ_CAD_DONE
    | IRQ_CAD_DETECTED
    | IRQ_PREAMBLE_DETECTED
    | IRQ_HEADER_VALID
    | IRQ_HEADER_ERR;
/// IRQs routed to DIO1: all but PREAMBLE_DETECTED and HEADER_ERR, which fire
/// on noise and are polled from the status register instead.
pub const DIO1_MASK: u16 = IRQ_MASK & !(IRQ_PREAMBLE_DETECTED | IRQ_HEADER_ERR);

// Device errors (Table 13-85).
pub const ERR_XOSC_START: u16 = 1 << 5;
