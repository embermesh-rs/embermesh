//! lilygo_techo, companion role.
#![no_std]
#![no_main]

fw_nrf::firmware!(fw_nrf::boards::lilygo_techo::LilygoTecho, Companion);
