//! LilyGo T-Beam 1W repeater with the RS-232 bridge: the `repeater` role built with
//! feature `rs232-bridge` (see `fw_esp::firmware!`); needs `rs232-bridge`.
#![no_std]
#![no_main]

fw_esp::firmware!(fw_esp::boards::LilygoTbeam1w, Repeater);
