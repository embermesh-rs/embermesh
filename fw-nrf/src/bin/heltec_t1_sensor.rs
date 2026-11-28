//! heltec_t1, sensor role.
#![no_std]
#![no_main]

fw_nrf::firmware!(fw_nrf::boards::heltec_t1::HeltecT1, Sensor);
