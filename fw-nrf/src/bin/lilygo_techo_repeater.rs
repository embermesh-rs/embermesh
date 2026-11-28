//! lilygo_techo, repeater role.
#![no_std]
#![no_main]

fw_nrf::firmware!(fw_nrf::boards::lilygo_techo::LilygoTecho, Repeater);
