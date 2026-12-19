//! LilyGo T-Beam 1W repeater with the ESP-NOW bridge: the `repeater` role built with
//! feature `espnow-bridge` (see `fw_esp::firmware!`); needs `espnow-bridge`.
#![no_std]
#![no_main]

fw_esp::firmware!(fw_esp::boards::LilygoTbeam1w, Repeater);
