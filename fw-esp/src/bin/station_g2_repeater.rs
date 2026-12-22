//! B&Q Station G2 repeater: one board and role, see `fw_esp::firmware!`.
#![no_std]
#![no_main]

fw_esp::firmware!(fw_esp::boards::StationG2, Repeater);
