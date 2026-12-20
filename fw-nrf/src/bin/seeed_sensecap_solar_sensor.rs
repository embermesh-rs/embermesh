//! seeed_sensecap_solar, sensor role.
#![no_std]
#![no_main]

fw_nrf::firmware!(
    fw_nrf::boards::seeed_sensecap_solar::SeeedSensecapSolar,
    Sensor
);
