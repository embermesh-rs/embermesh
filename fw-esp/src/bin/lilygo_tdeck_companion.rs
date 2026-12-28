//! lilygo t-deck companion: one board and role, see `fw_esp::firmware!`. Released
//! (feature `tdeck-ui`).
#![no_std]
#![no_main]

fw_esp::firmware!(fw_esp::boards::LilygoTdeck, Companion);
