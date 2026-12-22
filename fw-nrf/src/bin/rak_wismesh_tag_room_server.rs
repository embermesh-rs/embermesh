//! rak_wismesh_tag, room server role.
#![no_std]
#![no_main]

fw_nrf::firmware!(fw_nrf::boards::rak_wismesh_tag::RakWismeshTag, RoomServer);
