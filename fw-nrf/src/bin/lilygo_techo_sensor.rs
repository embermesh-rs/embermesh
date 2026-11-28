//! lilygo_techo, sensor role.
#![no_std]
#![no_main]

fw_nrf::firmware!(fw_nrf::boards::lilygo_techo::LilygoTecho, Sensor);
