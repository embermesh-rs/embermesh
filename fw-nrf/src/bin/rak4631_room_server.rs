//! rak4631, room server role.
#![no_std]
#![no_main]

fw_nrf::firmware!(fw_nrf::boards::rak4631::Rak4631, RoomServer);
