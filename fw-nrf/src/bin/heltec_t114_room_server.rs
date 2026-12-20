//! heltec_t114, room server role.
#![no_std]
#![no_main]

fw_nrf::firmware!(fw_nrf::boards::heltec_t114::HeltecT114, RoomServer);
