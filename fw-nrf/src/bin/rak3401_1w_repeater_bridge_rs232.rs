//! rak3401_1w, repeater role with the RS-232 bridge: the `repeater` role built with feature
//! `rs232-bridge` (see `fw_nrf::firmware!`); needs `rs232-bridge`.
#![no_std]
#![no_main]

fw_nrf::firmware!(fw_nrf::boards::rak3401_1w::Rak3401OneWatt, Repeater);
