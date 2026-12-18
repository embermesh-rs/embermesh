//! Heltec WiFi LoRa 32 V4-R8 room server: one board and role, see `fw_esp::firmware!`.
#![no_std]
#![no_main]

fw_esp::firmware!(fw_esp::boards::HeltecV4R8, RoomServer);
