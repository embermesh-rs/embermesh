//! LilyGo T-Beam Supreme sensor: one board and role, see `fw_esp::firmware!`.
#![no_std]
#![no_main]

fw_esp::firmware!(fw_esp::boards::LilygoTbeamSupreme, Sensor);
