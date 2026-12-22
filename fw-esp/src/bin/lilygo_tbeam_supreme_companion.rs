//! LilyGo T-Beam Supreme companion: one board and role, see `fw_esp::firmware!`.
#![no_std]
#![no_main]

fw_esp::firmware!(fw_esp::boards::LilygoTbeamSupreme, Companion);
