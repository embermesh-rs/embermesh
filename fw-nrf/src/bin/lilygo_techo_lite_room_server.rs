//! lilygo_techo_lite, room server role.
#![no_std]
#![no_main]

fw_nrf::firmware!(
    fw_nrf::boards::lilygo_techo_lite::LilygoTechoLite,
    RoomServer
);
