//! LilyGo T-Beam Supreme room server: one board and role, see `fw_esp::firmware!`.
#![no_std]
#![no_main]

fw_esp::firmware!(fw_esp::boards::LilygoTbeamSupreme, RoomServer);
