//! lilygo t-deck UI stress bench image: the companion with the UI under continuous full
//! redraws (feature `ui-stress`). Bench only, never shipped, released or signed.
#![no_std]
#![no_main]

fw_esp::firmware!(fw_esp::boards::LilygoTdeck, Companion);
