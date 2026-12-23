//! lilygo_techo_lite, companion role.
#![no_std]
#![no_main]

fw_nrf::firmware!(
    fw_nrf::boards::lilygo_techo_lite::LilygoTechoLite,
    Companion
);
