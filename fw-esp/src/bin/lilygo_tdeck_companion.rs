//! lilygo t-deck companion: one board and role, see `fw_esp::firmware!`. Development and test
//! only (feature `tdeck-ui`).
#![no_std]
#![no_main]

fw_esp::firmware!(fw_esp::boards::LilygoTdeck, Companion);
