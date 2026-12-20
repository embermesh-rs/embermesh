//! heltec_t114, sensor role.
#![no_std]
#![no_main]

fw_nrf::firmware!(fw_nrf::boards::heltec_t114::HeltecT114, Sensor);
