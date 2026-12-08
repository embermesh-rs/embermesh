//! heltec_t096, sensor role (development and test only: untested on hardware).
#![no_std]
#![no_main]

fw_nrf::firmware!(fw_nrf::boards::heltec_t096::HeltecT096, Sensor);
