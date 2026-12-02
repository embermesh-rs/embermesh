//! xiao esp32s3 room server with the broker uplink: the `room_server` role built with feature `wifi`
//! (see `fw_esp::firmware!`); needs `wifi`.
#![no_std]
#![no_main]

fw_esp::firmware!(fw_esp::boards::XiaoEsp32s3, RoomServer);
