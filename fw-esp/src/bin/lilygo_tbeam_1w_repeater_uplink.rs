//! LilyGo T-Beam 1W repeater with the broker uplink: the `repeater` role built with feature `wifi`
//! (see `fw_esp::firmware!`); needs `wifi`.
#![no_std]
#![no_main]

fw_esp::firmware!(fw_esp::boards::LilygoTbeam1w, Repeater);
