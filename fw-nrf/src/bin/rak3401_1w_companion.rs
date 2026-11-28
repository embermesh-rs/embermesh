//! rak3401_1w, companion role.
#![no_std]
#![no_main]

fw_nrf::firmware!(fw_nrf::boards::rak3401_1w::Rak3401OneWatt, Companion);
