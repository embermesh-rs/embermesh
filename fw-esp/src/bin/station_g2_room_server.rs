//! B&Q Station G2 room server: one board and role, see `fw_esp::firmware!`.
#![no_std]
#![no_main]

fw_esp::firmware!(fw_esp::boards::StationG2, RoomServer);
