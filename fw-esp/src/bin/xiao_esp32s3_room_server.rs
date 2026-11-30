//! xiao esp32s3 room server: one board and role, see `fw_esp::firmware!`.
#![no_std]
#![no_main]

fw_esp::firmware!(fw_esp::boards::XiaoEsp32s3, RoomServer);
