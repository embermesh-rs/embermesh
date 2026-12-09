//! seeed_t1000e, companion role.
#![no_std]
#![no_main]

fw_nrf::firmware!(fw_nrf::boards::seeed_t1000e::SeeedT1000e, Companion);
