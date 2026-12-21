//! seeed_wio_tracker_l1, room server role.
#![no_std]
#![no_main]

fw_nrf::firmware!(
    fw_nrf::boards::seeed_wio_tracker_l1::SeeedWioTrackerL1,
    RoomServer
);
