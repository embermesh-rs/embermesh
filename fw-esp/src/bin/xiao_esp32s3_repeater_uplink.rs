//! xiao esp32s3 repeater with the broker uplink: the `repeater` role built with feature `wifi`
//! (see `fw_esp::firmware!`); needs `wifi`.
#![no_std]
#![no_main]

fw_esp::firmware!(fw_esp::boards::XiaoEsp32s3, Repeater);
