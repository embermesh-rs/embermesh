//! seeed_sensecap_solar, room server role.
#![no_std]
#![no_main]

fw_nrf::firmware!(
    fw_nrf::boards::seeed_sensecap_solar::SeeedSensecapSolar,
    RoomServer
);
